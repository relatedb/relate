//! The `CALL` call-site rules: where a procedure call is the standalone
//! form — the whole statement — and the rules every other position
//! follows. [`CallSite`] is the one position vocabulary, and
//! [`validate_call_sites`] the one rule set, read by the statement-tree
//! validator and the local-procedure resolver alike.

use relate_error::{EngineError, ErrorKind};
use relate_parser::{CallProcedureClause, Clause, Statement, YieldMode};

use crate::ast::collect::union_chain;

/// Where a clause list sits, as the call-site rules judge its procedure
/// calls (live 2026.10). Each rule is one method below, exhaustive over the
/// sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallSite {
    /// The whole top-level statement: one query clause, no `UNION` arm and
    /// no `NEXT` part.
    Standalone,
    /// Any other top-level part: a longer clause list, a `UNION` arm, a
    /// `NEXT` part.
    QueryPart,
    /// A `CALL { … }` body or a `WHEN`/`ELSE` arm (each of its parts).
    Body,
    /// An `EXISTS`/`COUNT`/`COLLECT { … }` body (each of its parts).
    Expression,
}

impl CallSite {
    /// The top-level statement's position: [`CallSite::Standalone`] when the
    /// whole query is one clause with no `UNION` arm and no `NEXT` part,
    /// else [`CallSite::QueryPart`] for each of its parts. The front end's
    /// one spelling of the fact; the plan side's spelling over the lowered
    /// IR is `LogicalPlan::is_standalone_call_shape`.
    pub(crate) fn of_statement(stmt: &Statement) -> Self {
        if stmt.union.is_none() && stmt.next.is_none() && query_clause_count(&stmt.clauses) == 1 {
            CallSite::Standalone
        } else {
            CallSite::QueryPart
        }
    }

    /// Whether this is the standalone call: the one site where a call may
    /// omit its parentheses (42N36 elsewhere), yield `YIELD *` (42I43
    /// elsewhere) and take its columns without a written `YIELD`, and the
    /// one site where it may not filter with `YIELD … WHERE`.
    pub(crate) fn is_standalone(self) -> bool {
        self == CallSite::Standalone
    }

    /// Whether `clauses` may conclude with their last clause, the call
    /// `call` yielding its columns (42N71 otherwise): the standalone call
    /// may; a query part may not; a body's lone, unfiltered call may; an
    /// expression body's concluding call may, unless it is a lone call
    /// that filters with `YIELD … WHERE`.
    fn may_conclude_with(self, clauses: &[Clause], call: &CallProcedureClause) -> bool {
        let lone = query_clause_count(clauses) == 1;
        let filtered = call.where_expr.is_some();
        match self {
            CallSite::Standalone => true,
            CallSite::QueryPart => false,
            CallSite::Body => lone && !filtered,
            CallSite::Expression => !(lone && filtered),
        }
    }
}

/// The clauses that count toward a clause list's call position: a leading
/// `USE` routes the statement and is not a query clause (`USE neo4j CALL
/// db.labels() YIELD label` is the standalone call form).
fn query_clause_count(clauses: &[Clause]) -> usize {
    clauses
        .iter()
        .filter(|clause| !matches!(clause, Clause::Use(_)))
        .count()
}

/// The call-site rules over one clause list at `site`, each asking the
/// site: the parentheses, the `YIELD … WHERE` filter (on a standalone call
/// that omits its parentheses, the parentheses error comes first), `YIELD
/// *`, and the concluding `CALL … YIELD`. The separate 42N25 rule (a
/// non-void in-query call must name its columns) needs the procedure
/// registry and lives in the facade's `validate_calls`.
pub(crate) fn validate_call_sites(clauses: &[Clause], site: CallSite) -> Result<(), EngineError> {
    for clause in clauses {
        let Clause::CallProcedure(cp) = clause else {
            continue;
        };
        let filtered = cp.where_expr.is_some();
        if !cp.explicit_args && (!site.is_standalone() || filtered) {
            return Err(EngineError::semantic(
                ErrorKind::UnexpectedSyntax,
                "InvalidArgumentPassingMode: a procedure call is missing parentheses".to_string(),
            ));
        }
        if filtered && site.is_standalone() {
            return Err(EngineError::semantic(
                ErrorKind::InvalidClauseComposition,
                "InvalidClauseComposition: a standalone call cannot carry a WHERE clause"
                    .to_string(),
            ));
        }
        if cp.yields.mode() == YieldMode::Star && !site.is_standalone() {
            return Err(EngineError::semantic(
                ErrorKind::UnexpectedSyntax,
                "YIELD * is not allowed in in-query CALL".to_string(),
            ));
        }
    }
    if let Some(last @ Clause::CallProcedure(cp)) = clauses.last() {
        if cp.yields.present() && !site.may_conclude_with(clauses, cp) {
            return Err(EngineError::semantic(
                ErrorKind::IncompleteQuery,
                format!(
                    "incomplete query: a query cannot conclude with {} together with YIELD",
                    last.keyword()
                ),
            ));
        }
    }
    Ok(())
}

/// The call-site rules over every part of a statement block at `site`: its
/// own clauses, its `UNION` arms and its `NEXT` parts (each with its own
/// arms). The top-level statement is judged at its
/// [`CallSite::of_statement`] position, a `CALL { … }` body or a
/// `WHEN`/`ELSE` arm at [`CallSite::Body`], an `EXISTS`/`COUNT`/`COLLECT`
/// body at [`CallSite::Expression`].
pub(crate) fn validate_statement_call_sites(
    stmt: &Statement,
    site: CallSite,
) -> Result<(), EngineError> {
    std::iter::successors(Some(stmt), |stage| stage.next.as_deref())
        .flat_map(union_chain)
        .try_for_each(|part| validate_call_sites(&part.clauses, site))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_concluding_call_rejection_names_the_clause() {
        // The 42N71 rejection derives the offending clause's keyword from
        // the one parser table instead of hand-writing it.
        let stmt = relate_parser::parse("MATCH (n) CALL db.labels() YIELD label").unwrap();
        let err = validate_call_sites(&stmt.clauses, CallSite::QueryPart).unwrap_err();
        assert!(
            err.to_string().contains("cannot conclude with CALL"),
            "{err}"
        );
    }

    #[test]
    fn only_the_whole_statement_is_the_standalone_call_form() {
        // Every part of a top-level NEXT chain -- the first included -- and
        // every UNION arm is judged by the in-query call-site rules; a
        // leading USE does not count as a clause (live 2026.10).
        for (query, needle) in [
            (
                "MATCH (n) RETURN count(n) AS nodes NEXT CALL db.labels() YIELD label NEXT RETURN 1 AS done",
                "cannot conclude with CALL",
            ),
            (
                "MATCH (n) RETURN count(n) AS nodes NEXT CALL db.labels() YIELD label",
                "cannot conclude with CALL",
            ),
            (
                "CALL db.labels() YIELD label NEXT RETURN count(*) AS c",
                "cannot conclude with CALL",
            ),
            (
                "RETURN 1 AS a NEXT MATCH (n) CALL db.labels() YIELD label",
                "cannot conclude with CALL",
            ),
            (
                "RETURN 1 AS a NEXT CALL db.labels() YIELD label WHERE label = 'x'",
                "cannot conclude with CALL",
            ),
            ("RETURN 1 AS a NEXT CALL db.labels", "missing parentheses"),
            ("CALL db.labels NEXT RETURN 1 AS b", "missing parentheses"),
            (
                "RETURN 1 AS a NEXT CALL db.labels() YIELD * RETURN label",
                "YIELD * is not allowed",
            ),
            (
                "CALL db.labels() YIELD * RETURN label NEXT RETURN 1 AS b",
                "YIELD * is not allowed",
            ),
            (
                "RETURN 'a' AS label UNION CALL db.labels YIELD label RETURN label",
                "missing parentheses",
            ),
            (
                "CALL db.labels YIELD label RETURN label UNION RETURN 'a' AS label",
                "missing parentheses",
            ),
            (
                "CALL db.labels() YIELD * RETURN label UNION RETURN 'a' AS label",
                "YIELD * is not allowed",
            ),
            // A `CALL { … }` body is never the whole query either.
            (
                "CALL () { CALL db.labels() YIELD * } RETURN 1 AS z",
                "YIELD * is not allowed",
            ),
            (
                "CALL () { CALL db.labels() YIELD * RETURN label } RETURN label",
                "YIELD * is not allowed",
            ),
            (
                "CALL () { CALL db.labels YIELD label } RETURN 1 AS z",
                "missing parentheses",
            ),
            (
                "CALL () { CALL db.labels() YIELD label WHERE label = 'A' } RETURN 1 AS z",
                "cannot conclude with CALL",
            ),
            // A WHEN/ELSE arm follows the body rules, part by part.
            (
                "WHEN true THEN { MATCH (n) CALL db.labels() YIELD label }",
                "cannot conclude with CALL",
            ),
            (
                "WHEN true THEN { CALL db.labels YIELD label RETURN label }",
                "missing parentheses",
            ),
            (
                "WHEN true THEN { CALL db.labels() YIELD label WHERE label = 'A' }",
                "cannot conclude with CALL",
            ),
            (
                "WHEN true THEN { CALL db.labels() YIELD * RETURN label }",
                "YIELD * is not allowed",
            ),
            (
                "CALL () { WHEN true THEN { MATCH (n) CALL db.labels() YIELD label } } RETURN 1 AS z",
                "cannot conclude with CALL",
            ),
            // An EXISTS/COUNT/COLLECT body: in-query, but its call may
            // conclude it unless it is a lone filtered one.
            (
                "RETURN EXISTS { CALL db.labels YIELD label } AS e",
                "missing parentheses",
            ),
            (
                "RETURN EXISTS { CALL db.labels() YIELD label WHERE label = 'A' } AS e",
                "cannot conclude with CALL",
            ),
            (
                "RETURN COUNT { CALL db.labels() YIELD label WHERE label = 'A' } AS c",
                "cannot conclude with CALL",
            ),
            (
                "RETURN EXISTS { CALL db.labels() YIELD * } AS e",
                "YIELD * is not allowed",
            ),
        ] {
            let stmt = relate_parser::parse(query).unwrap_or_else(|err| panic!("{query}: {err}"));
            let err = crate::validate::validate_statement_tree(&stmt).unwrap_err().to_string();
            assert!(err.contains(needle), "{query}: {err}");
        }
        // A part that concludes properly, the unchained standalone call, and
        // a NEXT chain inside a `CALL { … }` body (whose parts may conclude
        // with `CALL … YIELD`) stay valid.
        for query in [
            "RETURN 1 AS a NEXT CALL db.labels() YIELD label RETURN label",
            "CALL db.labels() YIELD label RETURN label NEXT RETURN count(*) AS c",
            "CALL db.labels() YIELD label",
            "CALL db.labels() YIELD *",
            "USE neo4j CALL db.labels() YIELD label",
            "USE neo4j CALL db.labels() YIELD *",
            "USE neo4j CALL db.labels",
            "CALL () { RETURN 1 AS a NEXT CALL db.labels() YIELD label } RETURN 1 AS z",
            "CALL () { CALL db.labels() YIELD label WHERE label = 'A' RETURN label } RETURN label",
            "WHEN true THEN { CALL db.labels() YIELD label }",
            "WHEN true THEN { RETURN 1 AS a NEXT CALL db.labels() YIELD label }",
            "RETURN EXISTS { CALL db.labels() YIELD label } AS e",
            "RETURN EXISTS { MATCH (n) CALL db.labels() YIELD label } AS e",
            "RETURN EXISTS { MATCH (n) CALL db.labels() YIELD label WHERE label = 'A' } AS e",
            "RETURN COUNT { MATCH (n) CALL db.labels() YIELD label } AS c",
            "RETURN COLLECT { CALL db.labels() YIELD label RETURN label } AS l",
        ] {
            let stmt = relate_parser::parse(query).unwrap_or_else(|err| panic!("{query}: {err}"));
            crate::validate::validate_statement_tree(&stmt)
                .unwrap_or_else(|err| panic!("{query}: {err}"));
        }
    }
}
