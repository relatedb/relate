//! The FOREACH side-effect boundary — the one home of its policy, split
//! out of the dispatcher (the dispatch arm is a one-line delegation, like
//! the DDL arms).

use relate_core::Result;
use relate_ir::{Clause, Expr};
use relate_names::SmallName;

use super::dispatch::run_nested_clauses;
use super::scope::Scope;
use crate::ctx::{ExecCtx, QueryCtx};
use crate::eval::{eval, iterated};
use crate::row::Row;

/// Run a FOREACH clause over `rows`: the body is side effects, and its
/// produced rows are discarded (`run_nested_clauses`' result is dropped) —
/// a void CALL's rows and a conditional's merge are consumed by the
/// boundary by design.
///
/// The RETURN-inside-FOREACH composition is the *front end's* rule
/// (`validate_foreach_body`, the statically decidable home): the parser
/// admits the clause list, validation rejects the composition before
/// lowering, and this boundary does not re-scan the body. A caller that
/// bypasses validation therefore gets the body's RETURN executed and its
/// rows silently discarded — ownership, not a fail-closed backstop.
///
/// ADR-0395: each item's clause list is one nested clause-engine pass per
/// row, so a wide list compounds on the statement's budget like any other
/// nesting. FOREACH clauses are not the statement's operators: the nested
/// boundary is the explicit `None` site — no PROFILE facts cross it, and
/// no produced rows or statement result crosses it either. The body runs
/// under the enclosing scope with the loop variable's shadowing dropped
/// (`without_shadowed`): an importing or VALUE binding the body names
/// stays visible; the loop variable's own spelling is the body's.
pub(crate) fn exec_foreach(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    variable: &SmallName,
    list: &Expr,
    clauses: &[Clause],
    qctx: QueryCtx<'_>,
    outer_scope: Scope<'_>,
) -> Result<()> {
    let inner_scope = outer_scope
        .to_owned_scope()
        .map(|s| s.without_shadowed(variable));
    for row in rows {
        for value in iterated(eval(ctx.graph, row, list, ctx.params)?) {
            let mut inner = row.clone();
            inner.insert(variable.to_string(), value);
            run_nested_clauses(
                ctx.graph,
                clauses,
                ctx.params,
                vec![inner],
                qctx,
                Scope::from(inner_scope.as_ref()),
            )?;
        }
    }
    Ok(())
}
