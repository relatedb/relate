//! The `<search clause>` rule family: the SEARCH-clause
//! binding-variable, SCORE-conflict, and scope rules of
//! [`validate_search_clauses`].

use crate::ident_hash::IdentHashSet;
use relate_model::Spanned;
use relate_names::SmallName;

use relate_error::{EngineError, ErrorKind};
use relate_parser::{Clause, Expr, MatchClause, SearchClause, SearchKind};

use crate::ast::collect::{expr_mentions_variable, match_introduced_names};
use crate::ast::search_spec::{walk_search_spec, SearchSlot};

use super::static_literal::at_node;

/// `<search clause>` rules that don't fit any existing generic
/// scope tracker:
/// - The search query's self-reference ban (the search query can't
///   reference the binding variable it's about to produce).
/// - The binding variable reference must be declared by this same
///   MATCH statement's own pattern (its NODE/RELATIONSHIP value-type
///   half is checked at runtime, see `match_clause::execute_search_for_row`).
/// - The SCORE AS variable must not conflict with anything already
///   in scope, including the binding variable reference itself.
///
/// The pattern-shape restriction this battery once carried (one bound
/// variable, a single node or single-hop relationship, predicates only on
/// the binding) is gone: a searching MATCH keeps every pattern shape the
/// general MATCH machinery accepts (ADR-0678), so the shape family has no
/// validation rule here — the corpus that pinned the rejections now
/// expects their results.
///
/// The SCORE-conflict scope check builds `scope` by walking the body's clauses from
/// empty, deriving each clause's introduced names from
/// [`clause_introduced_names`]: a SEARCH clause sees the names earlier
/// clauses of the same linear body declared. (A CIP-213 NEXT stage starts a
/// fresh body -- its names are bound per stage on the lowered IR, not by
/// this pass.)
pub(crate) fn validate_search_clauses(clauses: &[Clause]) -> Result<(), EngineError> {
    let mut scope: IdentHashSet<SmallName> = IdentHashSet::default();

    for clause in clauses {
        match clause {
            // A searching MATCH is the one arm this fold spells itself: the
            // SEARCH rules need the clause's own pattern variables *before*
            // they enter the scope (the binding-reference check tests
            // against them, and the SCORE inserts must see them there
            // first), while [`clause_introduced_names`] unions the pattern
            // variables and the SCORE variable together — so this arm
            // consumes the same [`match_introduced_names`] split instead of
            // re-deriving it.
            Clause::Match(
                mc @ Spanned {
                    node:
                        MatchClause {
                            search: Some(search),
                            ..
                        },
                    ..
                },
            ) => {
                let (this_match_vars, score_vars) = match_introduced_names(mc);
                validate_search_clause_rules(search, &this_match_vars)
                    .map_err(|error| error.located(mc.span.0))?;
                scope.extend(this_match_vars);
                // The SCORE conflict, checked where the scope lifecycle lives: after
                // this MATCH's own variables have entered the scope, one
                // `insert` decides the conflict (and binds on win).
                for sv in score_vars {
                    if !scope.insert(sv.clone()) {
                        return Err(EngineError::semantic(
                            ErrorKind::VariableAlreadyDefined,
                            sv.with_str(relate_core::variable_already_defined_detail),
                        )
                        .located(mc.span.0));
                    }
                }
            }
            clause => crate::call_scope::advance_scope(&mut scope, clause),
        }
    }
    Ok(())
}

/// The SEARCH rules proper, extracted from the MATCH arm's scope
/// bookkeeping: the binding-variable reference, and the
/// source-specification rules -- the per-index kind×option compatibility
/// (on the index) and the self-reference rules (the `FOR` query and the
/// WEIGHT/CONSTANT controls, by slot) -- as one slot-tagged pass over the
/// (possibly nested, CIP-278) source tree, the first violation in walk
/// order stopping it. The window slots (LIMIT/SKIP) delegate to the
/// page-bounds constant-ness tier. The SCORE-conflict check stays with the
/// caller, which owns the scope lifecycle.
fn validate_search_clause_rules(
    search: &SearchClause,
    this_match_vars: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    if !this_match_vars.contains(&search.binding_var) {
        return Err(EngineError::semantic(
            ErrorKind::InvalidSearchVariableReference,
            format!(
                "'{}' must be a variable bound by this SEARCH clause's own MATCH statement",
                search.binding_var
            ),
        ));
    }

    walk_search_spec(
        &search.spec,
        // The kind×option compatibility policy, one spelling per kind and
        // one statement of its polarity: `WITH ANALYZER` and SKIP/OFFSET
        // are fulltext-only, and SKIP/OFFSET is the vector side's
        // rejection (CIP-225 grammar -- accepting SKIP on a VECTOR INDEX
        // silently deviates from the surface, round-4 review); the inner
        // WHERE serves both kinds (ADR-0678 -- the reference corpus runs
        // match-filter predicates on fulltext sources). The rejections
        // raise the typed `InvalidUseOfCommand` detail name.
        &mut |index| {
            match index.kind {
                SearchKind::Vector => {
                    if index.analyzer.is_some() {
                        return Err(EngineError::semantic(
                            ErrorKind::InvalidUseOfCommand,
                            "WITH ANALYZER cannot be used together with VECTOR INDEX".to_string(),
                        ));
                    }
                    if index.offset_expr.is_some() {
                        return Err(EngineError::semantic(
                            ErrorKind::InvalidUseOfCommand,
                            "SKIP cannot be used together with VECTOR INDEX".to_string(),
                        ));
                    }
                }
                SearchKind::Fulltext => {}
            }
            Ok(())
        },
        // The per-slot expression rules, one named rule per family: the
        // window slots (LIMIT/SKIP) state one window for a whole round, so
        // they must be constant expressions (the page-bounds tier,
        // ADR-1043); the self-reference family -- the search query (`FOR`),
        // the WEIGHT/CONSTANT controls and the per-row `WITH ANALYZER`
        // expression -- may read any incoming variable but not the clause's
        // own binding variable. The inner WHERE is deliberately excluded --
        // its predicate shape is `binding variable . property` (or the
        // binding variable itself), so it names the binding variable by
        // design.
        &mut |slot, expr| match slot {
            SearchSlot::InnerWhere => Ok(()),
            SearchSlot::Limit => window_bound(expr, "LIMIT"),
            SearchSlot::Offset => window_bound(expr, "SKIP"),
            SearchSlot::For => self_reference_slot(
                expr,
                "the search query cannot reference the binding variable",
                &search.binding_var,
            ),
            SearchSlot::Weight | SearchSlot::Constant => self_reference_slot(
                expr,
                "the WEIGHT or CONSTANT expression may not depend on the search clause \
                 binding variable",
                &search.binding_var,
            ),
            SearchSlot::Analyzer => self_reference_slot(
                expr,
                "the analyzer expression may not depend on the search clause binding variable",
                &search.binding_var,
            ),
        },
    )
}

/// One window bound's rule (ADR-1043): the page-bounds constant-ness
/// tier, located at the bound. The window states one round for a whole
/// clause, so a bound that reads any variable -- a pattern binding, an
/// incoming `WITH`/`VALUE` name, or the search binding itself -- or a
/// graph pattern is the 42N28 rejection, never silently collapsed to
/// the first row's window.
fn window_bound(expr: &Expr, what: &str) -> Result<(), EngineError> {
    at_node(expr, super::page_bounds::check_page_constant(expr, what))
}

/// One self-reference slot's rule (FulltextSearchAcceptance [59]/[60]):
/// the expression may reference any incoming variable but not the
/// search clause's own binding variable — the canonical outer-variable
/// reach ([`crate::ast::collect::expr_mentions_variable`], the same
/// question the searching MATCH's score-half classification asks),
/// located at the offending expression like every slot rule.
fn self_reference_slot(
    expr: &Expr,
    message: &str,
    binding_var: &SmallName,
) -> Result<(), EngineError> {
    if !expr_mentions_variable(expr, binding_var) {
        return Ok(());
    }
    at_node(
        expr,
        Err(EngineError::semantic(
            ErrorKind::SelfReferencingSearch,
            format!("{message} '{binding_var}'"),
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window expression (LIMIT or SKIP) reading a variable is
    /// rejected: the executor states one window per round, so a per-row
    /// window is refused at validation under every shape — the
    /// RETURN/WITH page-bounds constant-ness tier (42N28).
    #[test]
    fn a_window_reading_a_pattern_variable_is_rejected() {
        // Live Neo4j 2026.10.1 rejects the same LIMIT reads with 42N28
        // ("only statically inferrable patterns and variables are allowed
        // in 'LIMIT'"); the SKIP slot carries the same rule — a per-row
        // SKIP would page each row's window differently.
        for (query, text) in [
            (
                "MATCH (m:Movie) \
                 SEARCH m IN (FULLTEXT INDEX ft FOR 'x' LIMIT toInteger(m.keep)) \
                 RETURN m",
                "NonConstantExpression: LIMIT must be a non-negative integer constant",
            ),
            (
                "MATCH (m:Movie)-[]->() \
                 SEARCH m IN (FULLTEXT INDEX ft FOR 'x' LIMIT toInteger(m.keep)) \
                 RETURN m",
                "NonConstantExpression: LIMIT must be a non-negative integer constant",
            ),
            (
                "MATCH (m:Movie) \
                 SEARCH m IN (FULLTEXT INDEX ft FOR 'x' SKIP toInteger(m.keep) LIMIT 1) \
                 RETURN m",
                "NonConstantExpression: SKIP must be a non-negative integer constant",
            ),
        ] {
            let error =
                crate::validate::validate_statement_tree(&relate_parser::parse(query).unwrap())
                    .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NonConstantExpression, "{query}");
            assert_eq!(error.to_string(), text, "{query}");
        }
    }

    /// ADR-0678: the pattern-shape family no longer rejects — the corpus
    /// that pinned the rejections now expects their results, so the shapes
    /// parse and validate (their execution is pinned executor-side and in
    /// `relate/relate/tests/`).
    #[test]
    fn complex_search_match_patterns_validate() {
        for query in [
            "MATCH (seed:Person {name: 'Alice'}), (p:Person) \
             SEARCH p IN (FULLTEXT INDEX ft FOR 'brave' LIMIT 5) RETURN p",
            "MATCH (p:Person)-[:KNOWS*1..2]->(target:Person) \
             SEARCH p IN (FULLTEXT INDEX ft FOR 'brave' LIMIT 5) RETURN p",
            "MATCH (m:Movie)-[r]->() \
             SEARCH m IN (FULLTEXT INDEX ft FOR 'brave' LIMIT 5) RETURN m",
            "MATCH (m:Movie)-[]->(:Book) \
             SEARCH m IN (FULLTEXT INDEX ft FOR 'brave' LIMIT 5) RETURN m",
            "MATCH (movie:Movie), () \
             SEARCH movie IN (VECTOR INDEX v FOR [1.0] LIMIT 5) RETURN movie",
        ] {
            crate::validate::validate_statement_tree(&relate_parser::parse(query).unwrap())
                .unwrap_or_else(|error| panic!("{query}: {error}"));
        }
    }

    /// The CIP-224 rules that raise typed [`ErrorKind`]s render with their
    /// own detail name (the payload unchanged after it) -- pinned here
    /// because the rendered text is the error contract, raised by the
    /// validate battery before lowering.
    #[test]
    fn search_rules_raise_their_typed_kinds() {
        for (query, kind, text) in [
            (
                "MATCH (n) SEARCH m IN (FULLTEXT INDEX ft FOR 'x' LIMIT 1) RETURN n",
                ErrorKind::InvalidSearchVariableReference,
                "InvalidSearchVariableReference: 'm' must be a variable bound by this \
                 SEARCH clause's own MATCH statement",
            ),
            (
                "MATCH (n) SEARCH n IN (FULLTEXT INDEX ft FOR n.title LIMIT 1) RETURN n",
                ErrorKind::SelfReferencingSearch,
                "SelfReferencingSearch: the search query cannot reference the binding \
                 variable 'n'",
            ),
            (
                "MATCH (n) SEARCH n IN (FULLTEXT INDEX ft FOR 'x' LIMIT 1) SCORE AS n \
                 RETURN n",
                ErrorKind::VariableAlreadyDefined,
                "VariableAlreadyDefined: variable 'n' is already defined",
            ),
            (
                "MATCH (n) SEARCH n IN (VECTOR INDEX v FOR [1.0] WITH ANALYZER 'a' LIMIT 1) \
                 RETURN n",
                ErrorKind::InvalidUseOfCommand,
                "InvalidUseOfCommand: WITH ANALYZER cannot be used together with VECTOR INDEX",
            ),
            (
                "MATCH (n) SEARCH n IN (VECTOR INDEX v FOR [1.0] SKIP 1 LIMIT 1) RETURN n",
                ErrorKind::InvalidUseOfCommand,
                "InvalidUseOfCommand: SKIP cannot be used together with VECTOR INDEX",
            ),
        ] {
            let error =
                crate::validate::validate_statement_tree(&relate_parser::parse(query).unwrap())
                    .unwrap_err();
            assert_eq!(error.kind(), kind, "wrong kind for: {query}");
            assert_eq!(error.to_string(), text, "wrong text for: {query}");
        }
    }

    /// ADR-0678: the inner WHERE serves FULLTEXT sources — the old
    /// WHERE-with-FULLTEXT rejection is gone (the reference corpus runs
    /// match-filter predicates on fulltext indexes), and the remaining
    /// kind×option rejections keep firing.
    #[test]
    fn the_inner_where_serves_both_index_kinds() {
        crate::validate::validate_statement_tree(
            &relate_parser::parse(
                "MATCH (n) SEARCH n IN (FULLTEXT INDEX ft FOR 'x' WHERE n.p > 1 LIMIT 1) \
                 RETURN n",
            )
            .unwrap(),
        )
        .expect("the fulltext inner WHERE validates");
    }
}
