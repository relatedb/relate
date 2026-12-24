//! The `CALL { … } IN TRANSACTIONS` rules: the per-modifier scope and
//! shape rules — batch size and concurrency arguments, the retry
//! duration, `REPORT STATUS` — and the nested-call rule (where a
//! batched call may sit at all). Split from `subquery.rs` so each file
//! owns one concern.

use relate_core::{Error, Result};
use relate_ir::{Clause, InTransactions, Query};

use crate::expr_check::{check_expr, expr_non_static};
use crate::literal::{check_modifier_literal, ModifierSite};

use super::write::ClausePosition;
use super::Scope;

/// Whether a `CALL { … } IN TRANSACTIONS` sits anywhere in `query`'s
/// clause tree — the nested-call rule's one walk: a batched call may not
/// sit inside any `CALL { … }` body, directly or through a `FOREACH`
/// body's clauses. A `WHEN`/`ELSE` arm inside a call body is exempt —
/// its batched call runs as the arm's own statement, pinned by
/// `exec::conditional_tests`. The stage/part recursion rides
/// [`crate::query_any_clause`] (the one part-vs-`NEXT` spelling), never
/// a hand-rolled stage loop.
pub(super) fn contains_in_transactions(query: &Query) -> bool {
    crate::query_any_clause(query, &mut clause_in_transactions_at)
}

/// The per-clause half of [`contains_in_transactions`]: one top-level
/// clause of a part.
fn clause_in_transactions_at(clause: &Clause) -> bool {
    match clause {
        Clause::CallSubquery { query: body, .. } => {
            crate::clause_kind::clause_is_in_transactions(clause) || contains_in_transactions(body)
        }
        Clause::Foreach { clauses, .. } => clauses.iter().any(clause_in_transactions_at),
        _ => false,
    }
}

/// Validate one `IN TRANSACTIONS` modifier list. The `REPORT STATUS`
/// variable's binding is the caller's: it joins the CALL body's export set
/// in one post-CALL name-space check, so no half of the name space is
/// inserted (or collision-checked) before the other. The clause's
/// [`ClausePosition`] is the one position value the battery reads (the
/// `REPORT STATUS` terminality check's part and index).
pub(super) fn check_in_transactions_modifiers(
    tx: &InTransactions,
    scope: &Scope,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    position: ClausePosition<'_>,
) -> Result<()> {
    for expr in tx.exprs() {
        check_expr(scope.expr_ctx(), is_write_procedure, expr)?;
    }
    if let Some(n) = &tx.batch_size {
        check_modifier_literal(n, &ModifierSite::BATCH_SIZE)?;
    }
    if let relate_ir::Concurrency::Value(n) = &tx.concurrency {
        check_modifier_literal(n, &ModifierSite::CONCURRENCY)?;
        if expr_non_static(n) {
            return Err(Error::syntax(
                "NonStaticConcurrency: concurrency cannot reference row variables",
            ));
        }
    }
    if let relate_ir::OnError::Retry {
        duration: Some(duration),
        ..
    } = &tx.on_error
    {
        if expr_non_static(duration) {
            return Err(Error::syntax(
                "InvalidArgumentExpression: retry duration must be static",
            ));
        }
        check_modifier_literal(duration, &ModifierSite::RETRY_DURATION)?;
    }
    if tx.report_status.is_some() {
        // A failing batch aborts before any status row can be produced:
        // `ON ERROR FAIL` (the default when ON ERROR is absent) and
        // `RETRY … THEN FAIL` both project onto the same outcome.
        if tx.on_error.outcome() == relate_ir::RetryFallback::Fail {
            return Err(Error::syntax(
                "InvalidReportStatusUsage: REPORT STATUS requires ON ERROR CONTINUE, \
                 BREAK, or RETRY with THEN CONTINUE or THEN BREAK",
            ));
        }
        if position.is_terminal() {
            return Err(Error::syntax(
                "InvalidClauseComposition: REPORT STATUS cannot terminate a query",
            ));
        }
    }
    Ok(())
}
