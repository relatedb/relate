//! Guardrail 3 (ADR-0849): an unfiltered whole-store `MATCH (n)` that feeds a
//! write. ADR-0477 exempts write tails from the unbounded-read rule; this is
//! the one narrow shape of them that selects every node in the store.

use relate_error::EngineError;
use relate_names::SmallName;
use relate_parser::{Clause, MatchClause, PatternElement};

use super::{node_scope_step, safe_mode_violation};
use crate::ast::collect::is_updating_clause;
use crate::ident_hash::IdentHashSet;
use crate::validate::static_arithmetic::expr_is_bare_var;
use crate::validate::UniqueNodeKey;

const WHOLE_STORE_WRITE_SHAPE: &str = "an unfiltered MATCH (n) with no label, property or WHERE \
     feeding a DELETE, DETACH DELETE, SET or REMOVE of n selects every node in the store";

const WHOLE_STORE_WRITE_REMEDY: &str =
    "add a label and a WHERE to the MATCH so the write names the nodes it changes";

/// Guardrail 3: a non-optional `MATCH` of one bare node variable (no label,
/// property map, element `WHERE` or clause `WHERE`) that no earlier clause
/// bound, directly followed by write clauses that target that variable, is
/// refused. Any other shape — a label, a filter, a relationship, an
/// intervening `WITH`/`MATCH`, a variable bound earlier — is exempt by
/// construction: the rule reads the clause list and never the store's size.
pub(super) fn validate_whole_store_writes(
    clauses: &[Clause],
    _unique_keys: &[UniqueNodeKey],
) -> Result<(), EngineError> {
    let mut scope: IdentHashSet<SmallName> = IdentHashSet::default();
    for (at, clause) in clauses.iter().enumerate() {
        let whole_store = match clause {
            Clause::Match(mc) => bare_unbound_node(mc, &scope),
            _ => None,
        };
        if whole_store.is_some_and(|var| feeds_write(&clauses[at + 1..], var)) {
            return Err(safe_mode_violation(
                WHOLE_STORE_WRITE_SHAPE,
                WHOLE_STORE_WRITE_REMEDY,
            ));
        }
        scope = node_scope_step(clause, &scope);
    }
    Ok(())
}

/// Whether the run of updating clauses at the head of `tail` (the crate's one
/// classification, [`is_updating_clause`]) writes `var`.
fn feeds_write(tail: &[Clause], var: &SmallName) -> bool {
    tail.iter()
        .take_while(|clause| is_updating_clause(clause))
        .any(|clause| writes_node(clause, var))
}

/// The variable of a `MATCH (n)` that selects every node: not optional, one
/// path of one bare node element, no `WHERE` anywhere, no search, and `n` not
/// in the live scope.
fn bare_unbound_node<'a>(
    mc: &'a MatchClause,
    scope: &IdentHashSet<SmallName>,
) -> Option<&'a SmallName> {
    if mc.optional || mc.where_expr.is_some() || mc.search.is_some() || mc.pattern.len() != 1 {
        return None;
    }
    let path = &mc.pattern[0];
    if path.where_expr.is_some() || path.elements.len() != 1 {
        return None;
    }
    let PatternElement::Node(node) = &path.elements[0] else {
        return None;
    };
    let bare = node.label_expr.is_none() && !node.has_properties && node.where_expr.is_none();
    let var = node.variable.as_ref()?;
    (bare && !scope.contains(var)).then_some(var)
}

/// Whether a `DELETE`/`SET`/`REMOVE` clause names the node bound to `var`.
/// The other updating clauses (`CREATE`, `MERGE`, `FOREACH`) continue the
/// tail without writing the matched node.
fn writes_node(clause: &Clause, var: &SmallName) -> bool {
    match clause {
        Clause::Delete(dc) => dc.expressions.iter().any(|e| expr_is_bare_var(e, var)),
        Clause::Set(sc) => sc.items.iter().any(|item| {
            item.variable.as_ref() == Some(var)
                || item
                    .property
                    .as_ref()
                    .is_some_and(|p| expr_is_bare_var(&p.expr, var))
                || item
                    .labels_function
                    .as_ref()
                    .is_some_and(|(target, _)| expr_is_bare_var(target, var))
        }),
        Clause::Remove(rc) => rc.items.iter().any(|item| {
            item.variable.as_ref() == Some(var)
                || item
                    .property
                    .as_ref()
                    .is_some_and(|p| expr_is_bare_var(&p.expr, var))
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::validate::StatementPolicy;

    fn lower(query: &str, safe_mode: bool) -> Result<(), String> {
        crate::parse_and_lower_statement_with_policy(
            query,
            relate_core::PreviewFeatures::none(),
            StatementPolicy {
                safe_mode,
                ..StatementPolicy::default()
            },
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    #[test]
    fn a_whole_store_match_feeding_a_write_is_refused() {
        for query in [
            "MATCH (n) DETACH DELETE n",
            "MATCH (n) DELETE n",
            "MATCH (n) SET n.x = 1",
            "MATCH (n) SET n = {x: 1}",
            "MATCH (n) SET n += {x: 1}",
            "MATCH (n) SET n:Tagged",
            "MATCH (n) REMOVE n.x",
            "MATCH (n) REMOVE n:Tagged",
            "MATCH (n) SET n.x = 1 SET n.y = 2",
            "MATCH (n) SET n.x = 1 DETACH DELETE n",
            "MATCH (n) DETACH DELETE (n)",
            "MATCH (x) DETACH DELETE x",
            "MATCH (n) DELETE n RETURN 1 AS done",
            "MATCH (n) CREATE (:Log) DETACH DELETE n",
            "MATCH (n) MERGE (:Log {id: 1}) SET n.x = 1",
            "MATCH (n) FOREACH (i IN [1] | CREATE (:Log)) DELETE n",
            "MATCH (n) SET n.x = $v",
            "UNWIND [1] AS i MATCH (n) DETACH DELETE n",
            "CALL { MATCH (n) DETACH DELETE n }",
        ] {
            let error = lower(query, true).expect_err(query);
            assert!(error.contains("SafeModeViolation"), "{query}: {error}");
            assert!(
                error.contains("every node in the store"),
                "{query}: {error}"
            );
            lower(query, false).unwrap_or_else(|e| panic!("{query} off: {e}"));
        }
    }

    #[test]
    fn a_narrowed_or_separated_match_stays_allowed() {
        let mut rejected = Vec::new();
        for query in [
            "MATCH (n:Temp) DETACH DELETE n",
            "MATCH (n:A|B) DELETE n",
            "MATCH (n {id: 1}) DELETE n",
            "MATCH (n WHERE n.id = 1) DELETE n",
            "MATCH (n) WHERE n.id = $id DETACH DELETE n",
            "MATCH (n) WHERE n:Temp DELETE n",
            "MATCH (n) WITH n LIMIT 10 DELETE n",
            "MATCH (n) MATCH (n)-[:R]->() DELETE n",
            "MATCH (n)-[:R]->() DELETE n",
            "MATCH (a:A) MATCH (n) WHERE n.k = a.k DELETE n",
            "MATCH (n:Keep) WITH n MATCH (n) SET n.x = 1",
            "OPTIONAL MATCH (n) DELETE n",
            "MATCH (m:Keep) MATCH (n) SET m.x = 1",
            "MATCH (n) RETURN n LIMIT 5",
            "MATCH (n) WITH n LIMIT 10 SET n.x = 1",
            "MATCH (n) CREATE (:Log {id: id(n)})",
            "MATCH (a:A) DELETE a MATCH (n) RETURN n LIMIT 3",
            "MATCH p = (n)-->(m) DETACH DELETE m",
            "CREATE (n:Temp) WITH n MATCH (n) SET n.x = 1",
        ] {
            if let Err(e) = lower(query, true) {
                rejected.push(format!("{query}: {e}"));
            }
        }
        assert!(rejected.is_empty(), "must be admitted: {rejected:#?}");
    }
}
