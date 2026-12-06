//! Parallel morsel-driven execution over read-only MVCC snapshots.
//!
//! Uses `std::thread::scope` and lock-free `AtomicUsize` work stealing over
//! bounded morsels ([`BATCH_ROWS`] = 1024 nodes, or 64-lane MS-BFS chunks).
//! Always compiles to a serial no-op (`Ok(None)`) on `wasm32`.

use std::ops::ControlFlow;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(not(target_arch = "wasm32"))]
use relate_core::tokens::{available_headroom, rounded_logical_bytes};
use relate_core::{NodeId, Result};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::overlay::ExecGraph;
use crate::pattern_walk::CandidateStream;

/// Minimum candidate count before spawning worker threads for cheap `O(1)`
/// per-node scans, avoiding thread spawn overhead on point lookups and small
/// scans.
pub(crate) const MIN_PARALLEL_WORK: usize = 4 * BATCH_ROWS;

/// Minimum candidate count before spawning worker threads for multi-hop
/// pipelines (`hops >= 2`), where even 64 start nodes can fan out to millions
/// of traversed paths.
pub(crate) const MIN_PARALLEL_MULTI_HOP_WORK: usize = 64;

/// Minimum 64-lane MS-BFS chunks before spawning worker threads.
pub(crate) const MIN_PARALLEL_CHUNKS: usize = 4;

/// Work-granularity hint for [`run_stream_parallel`]: minimum candidate count
/// before spawning workers and whether chunk sizes should adapt below
/// [`BATCH_ROWS`] for high-fanout multi-hop pipelines.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct MorselWorkHint {
    pub(crate) min_starts: usize,
    pub(crate) adaptive_chunk: bool,
}

impl MorselWorkHint {
    /// Cheap `O(1)` per-node work (e.g. `StarDegreePlan` or 1-hop scans):
    /// require [`MIN_PARALLEL_WORK`] candidates and use full [`BATCH_ROWS`]
    /// morsels.
    pub(crate) const CHEAP: Self = Self {
        min_starts: MIN_PARALLEL_WORK,
        adaptive_chunk: false,
    };

    /// Multi-hop expansion (`hops >= 2` or `middle_len >= 1` in both-end
    /// degree folding): lower the threshold to [`MIN_PARALLEL_MULTI_HOP_WORK`]
    /// and split into ~4 balanced morsels per worker (`clamp(16, BATCH_ROWS)`).
    pub(crate) const MULTI_HOP: Self = Self {
        min_starts: MIN_PARALLEL_MULTI_HOP_WORK,
        adaptive_chunk: true,
    };

    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn chunk_size(self, total_ids: usize, max_workers: usize) -> usize {
        if self.adaptive_chunk {
            (total_ids / (max_workers.max(1) * 4)).clamp(16, BATCH_ROWS)
        } else {
            BATCH_ROWS
        }
    }
}

/// Lock-free work-stealing source of bounded [`NodeId`] morsel slices handed
/// to each worker inside [`run_stream_parallel`].
pub(crate) struct MorselSource<'s> {
    #[cfg(not(target_arch = "wasm32"))]
    kind: MorselSourceKind<'s>,
    #[cfg(target_arch = "wasm32")]
    _marker: std::marker::PhantomData<&'s ()>,
}

#[cfg(not(target_arch = "wasm32"))]
enum MorselSourceKind<'s> {
    Ids {
        ids: &'s [NodeId],
        prior_lids: &'s [Option<u32>],
        chunk_size: usize,
        count_reads: bool,
        cursor: &'s AtomicUsize,
        abort: &'s AtomicBool,
    },
    Partitions {
        partitions: &'s [crate::graph::NodeScanRange],
        chunk_size: usize,
        cursor: &'s AtomicUsize,
        abort: &'s AtomicBool,
    },
    SerialIds {
        ids: &'s [NodeId],
        prior_lids: &'s [Option<u32>],
        count_reads: bool,
        halted: &'s AtomicBool,
    },
}

impl MorselSource<'_> {
    /// Pull morsels until exhausted, aborted, or `on_batch` returns
    /// `ControlFlow::Break(())` or `Err`.
    pub(crate) fn for_each_batch(
        &self,
        worker_graph: &ExecGraph<'_>,
        mut on_batch: impl FnMut(&[NodeId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (worker_graph, &mut on_batch);
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        match self.kind {
            MorselSourceKind::Ids {
                ids,
                prior_lids,
                chunk_size,
                count_reads,
                cursor,
                abort,
            } => {
                let step = chunk_size.clamp(1, BATCH_ROWS);
                let num_chunks = ids.len().div_ceil(step);
                let mut dedup_buf = if prior_lids.is_empty() {
                    Vec::new()
                } else {
                    Vec::with_capacity(step)
                };
                loop {
                    if abort.load(Ordering::Relaxed) {
                        break;
                    }
                    worker_graph.check_cancelled()?;
                    let idx = cursor.fetch_add(1, Ordering::Relaxed);
                    if idx >= num_chunks {
                        break;
                    }
                    let start = idx * step;
                    let end = (start + step).min(ids.len());
                    let raw_batch = &ids[start..end];
                    let batch = if prior_lids.is_empty() {
                        if count_reads {
                            crate::ctx::count_node_reads(raw_batch.len() as u64);
                        }
                        raw_batch
                    } else {
                        // Parallel workers always execute against a read-only
                        // base snapshot (`has_no_pending_writes()`), so batch
                        // all prior-label dedup checks under one `nodes` guard.
                        worker_graph.base().filter_not_in_prior_labels_at(
                            raw_batch,
                            worker_graph.snapshot_ts(),
                            prior_lids,
                            &mut dedup_buf,
                        );
                        if dedup_buf.is_empty() {
                            continue;
                        }
                        if count_reads {
                            crate::ctx::count_node_reads(dedup_buf.len() as u64);
                        }
                        &dedup_buf
                    };
                    if let ControlFlow::Break(()) = on_batch(batch)? {
                        abort.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                Ok(())
            }
            MorselSourceKind::Partitions {
                partitions,
                chunk_size,
                cursor,
                abort,
            } => {
                let step = chunk_size.clamp(1, BATCH_ROWS);
                loop {
                    if abort.load(Ordering::Relaxed) {
                        break;
                    }
                    worker_graph.check_cancelled()?;
                    let idx = cursor.fetch_add(1, Ordering::Relaxed);
                    if idx >= partitions.len() {
                        break;
                    }
                    let part = partitions[idx];
                    worker_graph.for_each_node_chunk_in_range(part, step, None, |chunk| {
                        if abort.load(Ordering::Relaxed) {
                            return Ok(ControlFlow::Break(()));
                        }
                        worker_graph.check_cancelled()?;
                        crate::ctx::count_node_reads(chunk.len() as u64);
                        match on_batch(chunk)? {
                            ControlFlow::Continue(()) => Ok(ControlFlow::Continue(())),
                            ControlFlow::Break(()) => {
                                abort.store(true, Ordering::Relaxed);
                                Ok(ControlFlow::Break(()))
                            }
                        }
                    })?;
                }
                Ok(())
            }
            MorselSourceKind::SerialIds {
                ids,
                prior_lids,
                count_reads,
                halted,
            } => {
                if prior_lids.is_empty() {
                    for batch in ids.chunks(BATCH_ROWS) {
                        worker_graph.cancel_tick()?;
                        if count_reads {
                            crate::ctx::count_node_reads(batch.len() as u64);
                        }
                        if let ControlFlow::Break(()) = on_batch(batch)? {
                            halted.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                } else {
                    let mut buf = Vec::with_capacity(BATCH_ROWS);
                    for raw_batch in ids.chunks(BATCH_ROWS) {
                        worker_graph.cancel_tick()?;
                        // `run_stream_parallel` already checked `shared_read_view()`
                        // (no pending writes), so batch dedup under one `nodes` guard.
                        worker_graph.base().filter_not_in_prior_labels_at(
                            raw_batch,
                            worker_graph.snapshot_ts(),
                            prior_lids,
                            &mut buf,
                        );
                        if buf.is_empty() {
                            continue;
                        }
                        if count_reads {
                            crate::ctx::count_node_reads(buf.len() as u64);
                        }
                        if let ControlFlow::Break(()) = on_batch(&buf)? {
                            halted.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

/// Lock-free work-stealing source of fixed-size slices handed to each worker
/// inside [`run_chunks_parallel`].
pub(crate) struct ChunkSource<'s, T> {
    #[cfg(not(target_arch = "wasm32"))]
    items: &'s [T],
    #[cfg(not(target_arch = "wasm32"))]
    chunk_size: usize,
    #[cfg(not(target_arch = "wasm32"))]
    cursor: &'s AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    abort: &'s AtomicBool,
    #[cfg(target_arch = "wasm32")]
    _marker: std::marker::PhantomData<&'s [T]>,
}

impl<T> ChunkSource<'_, T> {
    /// Pull fixed-size chunks until exhausted, aborted, or cancelled.
    pub(crate) fn for_each_chunk(
        &self,
        worker_graph: &ExecGraph<'_>,
        mut on_chunk: impl FnMut(&[T]) -> Result<()>,
    ) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (worker_graph, &mut on_chunk);
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let num_chunks = self.items.len().div_ceil(self.chunk_size);
            loop {
                if self.abort.load(Ordering::Relaxed) {
                    break;
                }
                worker_graph.check_cancelled()?;
                let idx = self.cursor.fetch_add(1, Ordering::Relaxed);
                if idx >= num_chunks {
                    break;
                }
                let start = idx * self.chunk_size;
                let end = (start + self.chunk_size).min(self.items.len());
                on_chunk(&self.items[start..end])?;
            }
            Ok(())
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::cell::Cell;

    use crate::ctx::{
        add_phase_times, count_node_reads, is_phase_profiling_armed, node_reads, phase_times,
        replace_phase_profiling,
    };
    use crate::exec::profiling::{
        add_memo_counters, add_zone_skips, count_expand_into, count_frontier, count_hop_expands,
        count_neighbor_walks, expand_into_counters, frontier_counters, is_store_profiling_armed,
        memo_counters, replace_store_profiling, store_reads, zone_skips,
    };
    use crate::metrics::{
        ExpandIntoCounters, FrontierCounters, MemoCounters, PhaseTimes, StoreReads,
    };
    use crate::overlay::ExecGraph;

    /// Profiling arm flags captured on the coordinator before spawning workers.
    #[derive(Clone, Copy)]
    pub(super) struct WorkerProfileFlags {
        pub(super) phase_armed: bool,
        pub(super) store_armed: bool,
    }

    impl WorkerProfileFlags {
        pub(super) fn capture() -> Self {
            Self {
                phase_armed: is_phase_profiling_armed(),
                store_armed: is_store_profiling_armed(),
            }
        }
    }

    /// Per-worker PROFILE counter deltas and expression-budget bytes folded
    /// back into the coordinator after `std::thread::scope` joins.
    #[derive(Default)]
    pub(super) struct WorkerProfileDelta {
        node_reads: u64,
        hops: u64,
        neighbor_walks: u64,
        expand_into: ExpandIntoCounters,
        phases: PhaseTimes,
        frontier: FrontierCounters,
        zone_skips: u64,
        memo: MemoCounters,
        expr_bytes: u64,
        #[cfg(test)]
        path_fold_bindings: u64,
    }

    /// Snapshot taken on a worker thread after arming coordinator flags; drops
    /// restore the worker thread's prior arm flags even on panic.
    pub(super) struct WorkerProfileGuard {
        flags: WorkerProfileFlags,
        prev_phase: bool,
        prev_store: bool,
        start_node_reads: u64,
        start_store: StoreReads,
        start_expand_into: ExpandIntoCounters,
        start_phases: PhaseTimes,
        start_frontier: FrontierCounters,
        start_zone_skips: u64,
        start_memo: MemoCounters,
        #[cfg(test)]
        start_path_fold_bindings: u64,
    }

    impl WorkerProfileGuard {
        pub(super) fn enter(flags: WorkerProfileFlags) -> Self {
            let prev_phase = replace_phase_profiling(flags.phase_armed);
            let prev_store = replace_store_profiling(flags.store_armed);
            let start_store = if flags.store_armed {
                store_reads()
            } else {
                StoreReads::default()
            };
            let start_expand_into = if flags.store_armed {
                expand_into_counters()
            } else {
                ExpandIntoCounters::default()
            };
            let start_memo = if flags.store_armed {
                memo_counters()
            } else {
                MemoCounters::default()
            };
            let start_phases = if flags.phase_armed {
                phase_times()
            } else {
                PhaseTimes::default()
            };
            Self {
                flags,
                prev_phase,
                prev_store,
                start_node_reads: node_reads(),
                start_store,
                start_expand_into,
                start_phases,
                start_frontier: frontier_counters(),
                start_zone_skips: zone_skips(),
                start_memo,
                #[cfg(test)]
                start_path_fold_bindings: crate::exec::agg_fold::path_fold_bindings(),
            }
        }

        /// Capture the worker's counter deltas. Call **after** dropping all
        /// worker-local `WalkTallies` / `MemoState` owners so their drop
        /// flushes land in TLS first.
        pub(super) fn finish(self, worker_graph: &ExecGraph<'_>) -> WorkerProfileDelta {
            let mut delta = WorkerProfileDelta {
                node_reads: node_reads().saturating_sub(self.start_node_reads),
                frontier: frontier_counters().since(self.start_frontier),
                zone_skips: zone_skips().saturating_sub(self.start_zone_skips),
                expr_bytes: worker_graph.expression_budget_bytes(),
                #[cfg(test)]
                path_fold_bindings: crate::exec::agg_fold::path_fold_bindings()
                    .saturating_sub(self.start_path_fold_bindings),
                ..Default::default()
            };
            if self.flags.store_armed {
                let end_store = store_reads().since(self.start_store);
                delta.hops = end_store.hops;
                delta.neighbor_walks = end_store.neighbor_walks;
                delta.expand_into = expand_into_counters().since(self.start_expand_into);
                delta.memo = memo_counters().since(self.start_memo);
            }
            if self.flags.phase_armed {
                delta.phases = phase_times().since(self.start_phases);
            }
            delta
        }
    }

    impl Drop for WorkerProfileGuard {
        fn drop(&mut self) {
            replace_phase_profiling(self.prev_phase);
            replace_store_profiling(self.prev_store);
        }
    }

    impl WorkerProfileDelta {
        /// Fold this worker's counters and expression telemetry into the
        /// coordinator thread.
        pub(super) fn fold_into(self, coordinator_graph: &ExecGraph<'_>) {
            if self.node_reads > 0 {
                count_node_reads(self.node_reads);
            }
            if self.hops > 0 {
                count_hop_expands(self.hops);
            }
            if self.neighbor_walks > 0 {
                count_neighbor_walks(self.neighbor_walks);
            }
            if self.expand_into.probes > 0 {
                count_expand_into(self.expand_into);
            }
            if self.phases.seek_ns > 0 || self.phases.walk_ns > 0 {
                add_phase_times(self.phases);
            }
            if self.frontier != FrontierCounters::default() {
                count_frontier(self.frontier);
            }
            if self.zone_skips > 0 {
                add_zone_skips(self.zone_skips);
            }
            if self.memo != MemoCounters::default() {
                add_memo_counters(self.memo);
            }
            if self.expr_bytes > 0 {
                coordinator_graph.record_expression_bytes(self.expr_bytes);
            }
            #[cfg(test)]
            if self.path_fold_bindings > 0 {
                crate::exec::agg_fold::note_path_bindings(self.path_fold_bindings);
            }
        }
    }

    // Prevent nested parallel fan-out if a worker ever invokes a helper that
    // checks parallelism.
    thread_local! {
        static IN_PARALLEL_WORKER: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn in_parallel_worker() -> bool {
        IN_PARALLEL_WORKER.with(Cell::get)
    }

    pub(super) struct WorkerNestGuard(bool);

    impl WorkerNestGuard {
        pub(super) fn enter() -> Self {
            Self(IN_PARALLEL_WORKER.with(|c| c.replace(true)))
        }
    }

    impl Drop for WorkerNestGuard {
        fn drop(&mut self) {
            IN_PARALLEL_WORKER.with(|c| c.set(self.0));
        }
    }
}

/// Fast pre-check for whether parallel execution can engage on `graph`
/// (threads > 1, not already inside a worker, read-only snapshot without
/// pending writes, and non-`wasm32`). Callers can check this before opening a
/// [`CandidateStream`] so serial runs avoid extra work.
pub(crate) fn can_run_parallel(graph: &ExecGraph<'_>) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = graph;
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        relate_core::resolve_query_threads() > 1
            && !native::in_parallel_worker()
            && graph.shared_read_view().is_some()
    }
}

/// Size worker count from the active ledger's remaining headroom without
/// mutating `peak_bytes`, `peak_reserved`, or the backing `PeakPool`, halving
/// down to `2` if the pool is tight. Each spawned worker retains its own live
/// `WorkspaceCharge` directly against the shared `TokenLedger`.
/// Returns `None` when serial execution should be used (`max_workers <= 1`,
/// already inside a worker, or headroom cannot fit 2 workers).
#[cfg(not(target_arch = "wasm32"))]
fn reserve_workers(max_workers: usize, per_worker_bytes: u64) -> Option<usize> {
    if max_workers <= 1 || native::in_parallel_worker() {
        return None;
    }
    let Some(headroom) = available_headroom() else {
        return Some(max_workers);
    };
    let mut w = max_workers;
    while w >= 2 {
        let needed = rounded_logical_bytes((w as u64).saturating_mul(per_worker_bytes));
        if needed <= headroom {
            return Some(w);
        }
        w /= 2;
    }
    None
}

/// Run one `NodeId` slice through parallel morsel work-stealing if it meets
/// `hint.min_starts` and `reserve_workers` succeeds. Returns `Ok(true)` if
/// parallel workers ran, or `Ok(false)` when declined.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn run_ids_morsels<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    shared: &crate::overlay::SharedReadView<'_>,
    configured: usize,
    ids: &[NodeId],
    prior_lids: &[Option<u32>],
    count_reads: bool,
    hint: MorselWorkHint,
    per_worker_bytes: u64,
    abort: &AtomicBool,
    acc: &mut Acc,
    work: &Work,
    merge: &mut Merge,
) -> Result<bool>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>, &MorselSource<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    if ids.len() < hint.min_starts {
        return Ok(false);
    }
    let chunk_size = hint.chunk_size(ids.len(), configured);
    let num_chunks = ids.len().div_ceil(chunk_size);
    let Some(workers) = reserve_workers(configured.min(num_chunks), per_worker_bytes) else {
        return Ok(false);
    };
    let cursor = AtomicUsize::new(0);
    let source = MorselSource {
        kind: MorselSourceKind::Ids {
            ids,
            prior_lids,
            chunk_size,
            count_reads,
            cursor: &cursor,
            abort,
        },
    };
    spawn_workers(
        ctx,
        shared,
        workers,
        abort,
        acc,
        |worker_ctx| work(worker_ctx, &source),
        merge,
    )?;
    Ok(true)
}

/// Run a [`CandidateStream`] in parallel across read-only MVCC worker threads
/// using lock-free work stealing over bounded morsels sized by `hint`
/// ([`MorselWorkHint::CHEAP`] for `O(1)` per-node scans,
/// [`MorselWorkHint::MULTI_HOP`] for multi-hop expansions with adaptive
/// chunking).
///
/// Returns:
/// - `Ok(None)` when parallel execution is declined (threads <= 1, uncommitted
///   writes in overlay, work below `hint.min_starts`, tight memory pool,
///   or `wasm32`) — caller runs its serial path.
/// - `Ok(Some(acc))` when parallel execution completed and merged all workers.
/// - `Err(e)` when any worker failed (propagating the first error after
///   signaling siblings to abort at the next morsel boundary).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_stream_parallel<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    stream: &CandidateStream,
    hint: MorselWorkHint,
    per_worker_bytes: u64,
    init_acc: Acc,
    work: Work,
    mut merge: Merge,
) -> Result<Option<Acc>>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>, &MorselSource<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            stream,
            hint,
            per_worker_bytes,
            init_acc,
            work,
            &mut merge,
        );
        Ok(None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let configured = relate_core::resolve_query_threads();
        if configured <= 1 || native::in_parallel_worker() {
            return Ok(None);
        }
        let Some(shared) = ctx.graph.shared_read_view() else {
            return Ok(None);
        };

        match stream {
            CandidateStream::Ids(ids) => {
                let mut acc = init_acc;
                let abort = AtomicBool::new(false);
                if run_ids_morsels(
                    ctx,
                    &shared,
                    configured,
                    ids,
                    &[],
                    false,
                    hint,
                    per_worker_bytes,
                    &abort,
                    &mut acc,
                    &work,
                    &mut merge,
                )? {
                    Ok(Some(acc))
                } else {
                    Ok(None)
                }
            }
            CandidateStream::AllNodes => {
                let span = ctx.graph.base().node_scan_span();
                if span < hint.min_starts {
                    return Ok(None);
                }
                let partitions = ctx.graph.node_scan_partitions(configured * 8);
                if partitions.len() < 2 {
                    return Ok(None);
                }
                let Some(workers) =
                    reserve_workers(configured.min(partitions.len()), per_worker_bytes)
                else {
                    return Ok(None);
                };
                let chunk_size = hint.chunk_size(span, workers);
                let mut acc = init_acc;
                let cursor = AtomicUsize::new(0);
                let abort = AtomicBool::new(false);
                let source = MorselSource {
                    kind: MorselSourceKind::Partitions {
                        partitions: &partitions,
                        chunk_size,
                        cursor: &cursor,
                        abort: &abort,
                    },
                };
                spawn_workers(
                    ctx,
                    &shared,
                    workers,
                    &abort,
                    &mut acc,
                    |worker_ctx| work(worker_ctx, &source),
                    &mut merge,
                )?;
                Ok(Some(acc))
            }
            CandidateStream::LabelUnion(labels) => {
                if labels.is_empty() {
                    return Ok(Some(init_acc));
                }
                let mut acc = init_acc;
                let mut prior_lids: Vec<Option<u32>> = Vec::with_capacity(labels.len());
                for label in labels {
                    let ids = ctx.graph.live_node_ids_with_label(label);
                    if ids.is_empty() {
                        continue;
                    }
                    let _retained = ctx.graph.retain_bytes(
                        u64::try_from(std::mem::size_of_val(ids.as_slice()))
                            .expect("label ids bytes fit in u64"),
                    )?;
                    let halted = AtomicBool::new(false);
                    if !run_ids_morsels(
                        ctx,
                        &shared,
                        configured,
                        &ids,
                        &prior_lids,
                        true,
                        hint,
                        per_worker_bytes,
                        &halted,
                        &mut acc,
                        &work,
                        &mut merge,
                    )? {
                        let source = MorselSource {
                            kind: MorselSourceKind::SerialIds {
                                ids: &ids,
                                prior_lids: &prior_lids,
                                count_reads: true,
                                halted: &halted,
                            },
                        };
                        let part = work(ctx, &source)?;
                        merge(&mut acc, part)?;
                    }
                    if halted.load(Ordering::Relaxed) {
                        break;
                    }
                    prior_lids.push(ctx.graph.base().interned_label_id(label));
                }
                Ok(Some(acc))
            }
        }
    }
}

/// Signals `abort` on drop unless explicitly disarmed after a normal `Ok`
/// worker return, ensuring sibling workers exit promptly on both errors and
/// panics.
#[cfg(not(target_arch = "wasm32"))]
struct AbortOnDrop<'a> {
    abort: &'a AtomicBool,
    armed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> AbortOnDrop<'a> {
    fn new(abort: &'a AtomicBool) -> Self {
        Self { abort, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.abort.store(true, Ordering::Relaxed);
        }
    }
}

/// Canonical scoped worker-pool driver shared by [`run_stream_parallel`] and
/// [`run_chunks_parallel`]. Spawns `workers` threads, folds every worker's
/// PROFILE delta and expression telemetry back into `ctx.graph`, merges
/// outputs, propagates the first error, and rethrows any worker panic after
/// all threads have joined.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn spawn_workers<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    shared: &crate::overlay::SharedReadView<'_>,
    workers: usize,
    abort: &AtomicBool,
    acc: &mut Acc,
    work: Work,
    merge: &mut Merge,
) -> Result<()>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    let flags = native::WorkerProfileFlags::capture();
    let params = ctx.params;
    let principal = ctx.principal;

    // SAFETY: `spawn_workers` does not own or drop the caller's `LedgerGuard`;
    // the coordinator's guard remains installed for the entire `std::thread::scope`.
    let results: Vec<std::thread::Result<Result<(Out, native::WorkerProfileDelta)>>> = unsafe {
        relate_core::tokens::with_active_ledger_scope(|ledger_ref| {
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                for _ in 0..workers {
                    handles.push(s.spawn(|| {
                        relate_core::tokens::with_worker_ledger(ledger_ref, || {
                            let mut abort_guard = AbortOnDrop::new(abort);
                            let _nest = native::WorkerNestGuard::enter();
                            let profile = native::WorkerProfileGuard::enter(flags);
                            let worker_graph = shared.materialize();
                            let worker_ctx =
                                ExecCtx::new(&worker_graph, params).with_principal(principal);
                            let out = work(worker_ctx)?;
                            abort_guard.disarm();
                            // `work` has returned, so all worker-local `WalkTallies` and
                            // `MemoState` guards have already dropped and flushed into TLS.
                            let delta = profile.finish(&worker_graph);
                            Ok((out, delta))
                        })
                    }));
                }
                handles.into_iter().map(|h| h.join()).collect()
            })
        })
    };

    let mut first_panic: Option<Box<dyn std::any::Any + Send>> = None;
    let mut first_err = None;
    for joined in results {
        match joined {
            Ok(Ok((out, delta))) => {
                delta.fold_into(ctx.graph);
                if first_err.is_none() && first_panic.is_none() {
                    if let Err(e) = merge(acc, out) {
                        first_err = Some(e);
                    }
                }
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(payload) => {
                if first_panic.is_none() {
                    first_panic = Some(payload);
                }
            }
        }
    }
    if let Some(payload) = first_panic {
        std::panic::resume_unwind(payload);
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(())
}

/// Run fixed-size chunks of `items` (e.g. 64-lane MS-BFS seed chunks) in
/// parallel across read-only MVCC worker threads using lock-free work stealing.
///
/// Returns `Ok(None)` when serial execution should run (threads <= 1, pending
/// writes, fewer than `min_chunks` chunks, tight memory pool, or `wasm32`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_chunks_parallel<T, Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    items: &[T],
    chunk_size: usize,
    min_chunks: usize,
    per_worker_bytes: u64,
    init_acc: Acc,
    work: Work,
    mut merge: Merge,
) -> Result<Option<Acc>>
where
    T: Sync,
    Out: Send,
    Work: Fn(ExecCtx<'_>, &ChunkSource<'_, T>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            items,
            chunk_size,
            min_chunks,
            per_worker_bytes,
            init_acc,
            work,
            &mut merge,
        );
        Ok(None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let step = chunk_size.max(1);
        let num_chunks = items.len().div_ceil(step);
        if num_chunks < min_chunks.max(2) {
            return Ok(None);
        }
        let configured = relate_core::resolve_query_threads();
        if configured <= 1 || native::in_parallel_worker() {
            return Ok(None);
        }
        let Some(shared) = ctx.graph.shared_read_view() else {
            return Ok(None);
        };
        let Some(workers) = reserve_workers(configured.min(num_chunks), per_worker_bytes) else {
            return Ok(None);
        };

        let cursor = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let source = ChunkSource {
            items,
            chunk_size: step,
            cursor: &cursor,
            abort: &abort,
        };
        let mut acc = init_acc;
        spawn_workers(
            ctx,
            &shared,
            workers,
            &abort,
            &mut acc,
            |worker_ctx| work(worker_ctx, &source),
            &mut merge,
        )?;
        Ok(Some(acc))
    }
}
