//! The clause loop's two pre-loop admissions: the statistics
//! short-circuit gate (LABS-370/ADR-0589/ADR-0611) and the ADR-0641
//! batch-major generator tail — both asked once, before the first
//! clause runs.

use relate_core::{Error, Result};
use relate_ir::Clause;

use crate::ctx::{ExecCtx, QueryCtx};
use crate::row::Row;

use super::super::batch_tail::{BatchTail, BATCH_ROWS};
use super::super::load_csv::load_csv_feed;
use super::super::scope::ExecScope;
use super::super::stats_short_circuit::stats_short_circuit;
use super::super::QueryResult;
use super::{run_clause_loop, ClauseMode, Terminal};

/// LABS-370 (v1): the count-only short-circuit — a whole-population
/// count answers from the maintained statistics (the label counts, the
/// rel-type counts, the (label, type, end-label) pair counts) instead
/// of scanning its population. Only without the PROFILE site
/// attached: a PROFILE run must observe the plan it describes, and
/// the count operator's self-describing plan node + its 0-db-hit
/// facts are the follow-up phase.
///
/// The incoming seed rows ride along (round 3, F-1-3): the
/// short-circuit answers a whole-population count — one unbound
/// seed row. A stage seeded with the previous stage's rows (a
/// NEXT/WHEN/ELSE body) must answer N × population, so the
/// recognizer declines on anything but that one row.
/// ADR-0589: the grouped label aggregates answer from the
/// maintained label-set counts under the same exactness window.
/// The statistics short-circuits, one ladder: the count-only
/// operator (LABS-370), the label-set groups (ADR-0589), and the
/// index-backed aggregates over one labeled property (ADR-0611)
/// — tried in order behind one eligibility gate.
pub(super) fn stats_short_circuit_gate(
    ctx: ExecCtx<'_>,
    clauses: &[Clause],
    seed_rows: &[Row],
    scope: Option<&ExecScope>,
) -> Result<Option<(Vec<Row>, Option<QueryResult>)>> {
    Ok(stats_short_circuit(ctx, clauses, seed_rows, scope)?
        .map(|(rows, result)| (rows, Some(result))))
}

/// The ADR-0641 batch-major driver: pull the generator's records in bounded
/// batches and run the tail once per batch over that batch's rows, all on
/// this statement's one scratch — no implicit per-batch commit, the redo is
/// the transaction's own state. Each batch's rows are dropped once the tail
/// consumed them, so the inter-clause container never exceeds one batch.
///
/// The tail runs on the dispatcher's already-built `ctx` (it is `Copy`) —
/// the statement's one context, its strategy view rebased past the
/// consumed `LOAD CSV` head (`at_clause_offset(1)`), so the tail's `MATCH`
/// clauses run with the planner's `MatchStrategy` (ADR-0737), never `None`
/// — and through `run_clause_loop` directly, so the once-per-statement
/// admissions are not re-asked per batch: the loop and its shared
/// clause-exit tail run once per batch on that one ctx.
///
/// The admitted tail's terminal clause is a `CREATE`, which projects
/// nothing, so the statement carries no result and the returned rows are
/// empty: a write statement's answer is its statistics, never its rows.
pub(super) fn run_generator_batches(
    mode: ClauseMode,
    ctx: ExecCtx<'_>,
    head: BatchTail<'_>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    scope: Option<&ExecScope>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let mut feed = load_csv_feed(ctx, rows, head.generator, false)?;
    loop {
        ctx.graph.check_cancelled()?;
        let batch: Vec<Row> = feed.by_ref().take(BATCH_ROWS).collect::<Result<_>>()?;
        if batch.is_empty() {
            break;
        }
        // The tail's terminal rows are the batch's own working set (a
        // `MATCH* CREATE` passes through 1:1); the statement has no
        // projection, so they are dropped with the batch, never held. The
        // admitted tail projects nothing, so its result is always `None` —
        // refused loudly where the empty return relies on it.
        let (_, result) = run_clause_loop(
            ctx,
            mode,
            head.tail,
            batch,
            qctx,
            None,
            scope,
            Terminal::Land,
        )?;
        if result.is_some() {
            return Err(Error::internal("the admitted tail projected a result"));
        }
    }
    Ok((Vec::new(), None))
}
