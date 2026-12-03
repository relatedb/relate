//! The nested-aggregation rule: an aggregating call must not carry
//! another aggregating call anywhere inside its arguments
//! (`count(count(*))`, `max(CASE WHEN false THEN count(*) ELSE 25 END)`,
//! `size(collect(sum(x)))`), in any projection clause of any statement
//! body — the top level's clause loop, a `CALL { … }` subquery body, a
//! `WHEN`/`ELSE` arm, a UNION arm beyond the head, a NEXT stage, or an
//! `EXISTS`/`COUNT`/`COLLECT { … }` subquery body.
//!
//! The concern is split from the root (REL8-2590) beside its siblings
//! (`order_by`, `non_aggregating`, `ambiguity`): the root's scope driver
//! invokes both halves — the per-item check inside
//! `check_projection_items`, ahead of the non-constant and ambiguity
//! checks so the historical per-item error order is preserved, and the
//! statement-tree pass after its clause loop.

use relate_error::{EngineError, ErrorKind};
use relate_parser::{Clause, ReturnItem, Statement};

use crate::agg::contains_aggregation_anywhere;
use crate::ast::stmt_ref::StmtRef;
use crate::ast::tree::walk_statement_tree;

use super::{check_agg_args_with, projection_parts};

/// Check for nested aggregation: an aggregating call carrying another
/// aggregating call anywhere inside its arguments, e.g. the direct
/// `count(count(*))`. Both sides of the check read the full reach: the
/// walk descends into every expression child ([`walk_expr`](crate::ast::tree::walk_expr)'s
/// descent — a scalar wrapper's arguments included, so the `collect(…)`
/// inside `size(collect(sum(x)))` is visited and its own arguments
/// checked) and each argument is tested with
/// [`contains_aggregation_anywhere`], so an aggregate hidden in a `CASE`
/// arm, a list or map literal, or an `IN` operand rejects too. Subquery
/// bodies stay opaque here (they open their own aggregation scope) —
/// their own projection items are the statement-tree pass below
/// ([`check_nested_aggregation_in_statement_tree`]).
fn check_nested_aggregation(expr: &relate_parser::Expr) -> Result<(), EngineError> {
    // The full-reach edge filter: every expression child, the same reach
    // `contains_where`'s `Reach::Full` admits.
    check_agg_args_with(
        expr,
        contains_aggregation_anywhere,
        ErrorKind::NestedAggregation,
        "aggregation functions cannot be nested",
        |_, _| true,
    )
}

/// The one per-projection statement of the nested-aggregation rule:
/// every item of one projection clause answers
/// [`check_nested_aggregation`]. Both invocation sites ride this helper
/// — the scope driver's item checks and the whole-tree pass's clause
/// visitor ([`check_nested_aggregation_in_statement_tree`]) — so which
/// projection positions carry the rule is decided in one place.
pub(super) fn check_nested_aggregation_in_items(items: &[ReturnItem]) -> Result<(), EngineError> {
    items
        .iter()
        .try_for_each(|item| check_nested_aggregation(&item.expr))
}

/// The nested-aggregation rule over every statement body: the clause
/// visitor of the one whole-tree walk ([`walk_statement_tree`]) reaches
/// the projection clauses of every nested body — `CALL { … }` subquery
/// bodies at any depth, `WHEN`/`ELSE` arms, UNION arms beyond the head,
/// NEXT stages, and `EXISTS`/`COUNT`/`COLLECT { … }` subquery bodies —
/// so each body's items answer the same scope-free rule the top-level
/// clause loop applies, and `CALL () { … RETURN count(count(*)) AS k }
/// RETURN k` rejects exactly like the top-level spelling instead of
/// silently answering a value. The head's own clauses re-answer the
/// driver loop's check through the same one helper
/// ([`check_nested_aggregation_in_items`]), a no-op: the loop already
/// passed them, and the check is pure. That loop keeps its own
/// invocation deliberately — the nesting check must interleave with the
/// non-constant and ambiguity checks per item, ahead of the next item,
/// which a tail pass cannot spell; removing it would flip which error a
/// doubly-violating item list reports first. The other projection
/// checks stay top-level-only (they are scope-sensitive — they track
/// bindings across the enclosing body's clause sequence, which a nested
/// body cannot see soundly), while nested aggregation reads one item at
/// a time and applies everywhere a projection item can sit.
pub(super) fn check_nested_aggregation_in_statement_tree(
    stmt: &Statement,
) -> Result<(), EngineError> {
    let mut check_items = |clause: &Clause| match projection_parts(clause) {
        Some(parts) => check_nested_aggregation_in_items(parts.items),
        None => Ok(()),
    };
    let mut skip_stmt = |_: StmtRef<'_>| -> Result<(), EngineError> { Ok(()) };
    let mut skip_expr = |_: &relate_parser::Expr| Ok(());
    walk_statement_tree(stmt, &mut skip_stmt, &mut check_items, &mut skip_expr)
}
