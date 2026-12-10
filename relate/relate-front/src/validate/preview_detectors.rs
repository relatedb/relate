//! The front's inline AST detectors for the ADR-0371 preview gates: the
//! predicates `preview_gate::detector_uses` dispatches to, one per detector
//! site, each riding the statement-wide existence walks of the parent
//! module. (The float16 and graph-type gates keep their own submodules.)

use relate_error::EngineError;
use relate_parser::{Clause, ExprKind, SearchSpec, Statement};

use super::{statement_any_clause, statement_any_expr, statement_any_hit};

/// Whether the statement's AST names a CIP-278 `COMBINE` source anywhere
/// (a MATCH search clause, at any subquery depth) -- the predicate the
/// ADR-0371 `hybrid-search` preview gate checks before lowering. A walk
/// error propagates: the gate never answers "no" over a tree it could not
/// walk.
pub(crate) fn statement_uses_hybrid_search(stmt: &Statement) -> Result<bool, EngineError> {
    statement_any_clause(stmt, |clause| {
        matches!(
            clause,
            Clause::Match(match_clause)
                if match_clause
                    .search
                    .as_ref()
                    .is_some_and(|search| matches!(search.spec, SearchSpec::Combine(_)))
        )
    })
}

/// Whether the statement's AST uses one of the four Cypher 25 chronological
/// comparison operators anywhere (at any subquery depth) -- the predicate
/// the ADR-0371 `chronological-comparisons` preview gate checks before
/// anything of the statement validates or lowers. The operators always
/// parse into the `ExprKind::ChronologicalCompare` node (the parser recognizes
/// them contextually after `IS`, so no wider grammar changes), and the
/// gate decides only whether a statement carrying one may run. A walk error
/// propagates: the gate never answers "no" over a tree it could not walk.
pub(crate) fn statement_uses_chronological_comparisons(
    stmt: &Statement,
) -> Result<bool, EngineError> {
    statement_any_expr(stmt, |expr| {
        matches!(&expr.kind, ExprKind::ChronologicalCompare(_))
    })
}

/// Whether the statement's AST uses the `PATH [ ... ]` constructor anywhere --
/// the predicate the ADR-0371 `path-construction` preview gate checks. A walk
/// error propagates, as for the other detectors.
pub(crate) fn statement_uses_path_construction(stmt: &Statement) -> Result<bool, EngineError> {
    statement_any_expr(stmt, |expr| {
        matches!(&expr.kind, ExprKind::PathConstruct(_))
    })
}

/// Whether the statement's AST carries a GQL `VALUE` definition anywhere —
/// a `VALUE` clause at any statement-block head, brace-isolated arm or
/// nested body, at any subquery depth. The one predicate the ADR-0371
/// `gql-value` preview gate checks AND the local-callable resolver reads
/// (its rewrites take the VALUE-isolating wrapper for a body that carries
/// one), derived from the one accessor — [`crate::ast::stmt_ref::StmtRef::all_value_defs`],
/// the same list every VALUE pass walks — so the gate cannot drift from
/// the lists the passes themselves read.
pub(crate) fn statement_uses_gql_value(stmt: &Statement) -> Result<bool, EngineError> {
    statement_any_hit(stmt, |node| node.has_value_defs(), |_| false)
}

/// Whether the statement's AST writes the `SIMPLE` path mode on any path
/// pattern — a clause pattern list or an expression-embedded pattern, at
/// any subquery depth. The predicate the ADR-0371 `simple-path-mode`
/// preview gate checks.
pub(crate) fn statement_uses_simple_path_mode(stmt: &Statement) -> Result<bool, EngineError> {
    use crate::ast::collect::{clause_patterns, pattern_of_expr};
    fn simple(path: &relate_model::Spanned<relate_parser::PatternPath>) -> bool {
        path.mode == Some(relate_parser::PathMode::Simple)
    }
    statement_any_hit(
        stmt,
        |node| {
            node.clauses()
                .iter()
                .filter_map(clause_patterns)
                .flatten()
                .any(simple)
        },
        |expr| pattern_of_expr(expr).is_some_and(simple),
    )
}
