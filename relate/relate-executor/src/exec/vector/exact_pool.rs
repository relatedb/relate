//! The exact vector scan's node arm on the canonical morsel pool (ADR-0879,
//! ADR-0791). Split from the scan orchestration in `exec::vector` so the
//! per-candidate fold, its scoring and the pool drive have one home — the
//! `mod rerank` precedent.

use relate_core::{Result, Value};

use crate::ctx::ExecCtx;
use crate::exec::candidates::{enumerated_node_prop, index_population, TopWindow};
use crate::exec::parallel::{run_chunks_parallel, ChunkSource};
use crate::exec::parallel_budget::vector_scan_budget;
use crate::exec::search_filters::{search_filter_passes, PreparedSearchFilter};
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;
use crate::vector_config::StorableMetric;
use crate::vector_similarity::{value_coords, PreparedQuery};

use super::rerank::{charge_cancel_ticks, exact_fold};
use super::{node_filters_pass, VectorScan};

// The exact scan's parallel-engagement count (ADR-0879), take-and-reset by
// the facade's tests to pin that a large population takes the pool's morsels
// instead of the serial loop. Process-wide (a `SharedCounter`): the facade
// may answer a query on a thread the reading test does not run on. The key is
// the index population's labels, so one test's scans do not bleed into
// another's reading when the shared integration binary runs them
// concurrently.
#[cfg(any(test, feature = "test-hooks"))]
static PARALLEL_VALUE_SCANS: crate::graph::build_counter::SharedCounter =
    crate::graph::build_counter::SharedCounter::new();

/// Take the number of exact vector scans over the index population named by
/// `labels` (its labels joined by `,`) that ran on the morsel pool,
/// resetting it — the test seam behind the off-by-default `test-hooks`
/// feature.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn take_vector_parallel_scans(labels: &str) -> u64 {
    PARALLEL_VALUE_SCANS.take(labels)
}

#[cfg(any(test, feature = "test-hooks"))]
fn note_parallel_value_scan(labels: &[String]) {
    PARALLEL_VALUE_SCANS.bump(&labels.join(","));
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn note_parallel_value_scan(_labels: &[String]) {}

/// One carrier's score from its stored indexed value: the coordinate parse
/// and the metric kernel, the one spelling both scan arms share.
pub(super) fn score_candidate(
    metric: StorableMetric,
    prepared: &PreparedQuery<'_>,
    value: Option<&Value>,
) -> Option<f64> {
    value_coords(value?)?.score(metric, prepared)
}

/// One population slice through the exact-rerank fold (`rerank::exact_fold`):
/// the companion's chunked cancellation charge, the single-key carrier read
/// (ADR-0706 decision 3), the score, and the filter-gated window admission.
/// The one body every worker's morsel and the serial fallback run.
fn fold_ids(
    graph: &ExecGraph<'_>,
    ids: impl Iterator<Item = i64>,
    top: &mut TopWindow,
    scan: &VectorScan<'_>,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<()> {
    let (property, metric, prepared) = (&scan.property, scan.metric, &scan.query);
    exact_fold(
        ids,
        top,
        |row| charge_cancel_ticks(graph, row),
        |id| {
            score_candidate(
                metric,
                prepared,
                enumerated_node_prop(graph, id, property).as_ref(),
            )
        },
        |id| node_filters_pass(graph, id, filters),
    )
}

/// The relationship population's exact scan: one sweep over the records the
/// base exposes (no per-type postings), each carrying its properties in hand.
/// Serial by design (ADR-0879) — a record sweep, not an id slice — but the
/// same window shape and the same chunked cancellation charge as the node
/// arm, so both arms of `value_window` are one policy.
pub(super) fn relationship_window(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    property: &str,
    metric: StorableMetric,
    prepared: &PreparedQuery<'_>,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<TopWindow> {
    let mut top = TopWindow::vector_window(limit);
    for (row, (id, properties)) in index_population(graph, detail).into_iter().enumerate() {
        charge_cancel_ticks(graph, row)?;
        if let Some(score) = score_candidate(metric, prepared, properties.get(property)) {
            top.push_if_passes(score, id, || {
                search_filter_passes(graph, id, &properties, filters)
            })?;
        }
    }
    Ok(top)
}

/// The node population's exact scan: the ids sliced into
/// [`ParallelBudget::decide`]'s morsels on the pool, or — when the pool
/// declines (threads <= 1, pending writes, a nested worker, tight headroom,
/// `wasm32`, or a work estimate below the threshold) — the identical
/// `fold_ids` body over the whole population. One body, one window shape; the
/// mode is the pool's decision, never a second implementation.
///
/// The merge is order-independent and the result is identical to the serial
/// scan: a candidate in the global top-k has fewer than `k` better candidates
/// in its own morsel share, so it survives that worker's window; the
/// coordinator's window then ranks the survivors under the same total order
/// (`f32`-exact scores, element id ascending on ties). Filters keep their
/// pre-ranking semantics — a row's other properties are read only when the
/// window that would keep it is evaluated in that worker, so a parallel run
/// may read the filter of a row the global window later drops; the retained
/// answer is unchanged.
pub(super) fn node_window(
    ctx: ExecCtx<'_>,
    ids: &[i64],
    scan: &VectorScan<'_>,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<TopWindow> {
    let detail = &scan.detail;
    let (budget, per_worker_bytes) = vector_scan_budget(ids.len(), scan.query.dimension(), limit);
    let Some(merged) = run_chunks_parallel(
        ctx,
        ids,
        budget,
        per_worker_bytes,
        TopWindow::vector_window(limit),
        |worker_ctx, source: &ChunkSource<'_, i64>| {
            // The worker's own `limit`-sized window is its bounded state, so
            // it is charged like every parallel operator's per-worker scratch
            // (ADR-0463): inside the worker-ledger scope `spawn_workers`
            // installs, the charge folds into the statement's ledger and the
            // operator's PROFILE peak (ADR-0871).
            let _window_charge =
                relate_core::tokens::WorkspaceCharge::retain_with(|| per_worker_bytes)?;
            let mut top = TopWindow::vector_window(limit);
            source.for_each_chunk(worker_ctx.graph, |chunk| {
                fold_ids(
                    worker_ctx.graph,
                    chunk.iter().copied(),
                    &mut top,
                    scan,
                    filters,
                )
            })?;
            Ok(top.into_sorted_rows())
        },
        |acc: &mut TopWindow, rows| {
            for (id, score) in rows {
                acc.push(score, id);
            }
            Ok(())
        },
    )?
    else {
        let mut top = TopWindow::vector_window(limit);
        fold_ids(ctx.graph, ids.iter().copied(), &mut top, scan, filters)?;
        return Ok(top);
    };
    note_parallel_value_scan(&detail.labels);
    Ok(merged)
}
