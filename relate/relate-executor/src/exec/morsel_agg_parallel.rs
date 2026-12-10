//! Parallel and unified degree-count execution for grouped and ungrouped
//! `morsel_agg` (ADR-0791).
//!
//! Each scoped worker owns a local [`AggregateSink`] (charging the shared
//! coordinator [`relate_core::tokens::TokenLedger`] via `WorkerLedgerGuard`)
//! and returns an owned [`PartialSink`]. The coordinator merges each
//! `PartialSink` sequentially via [`AggAccum::merge_from`] and drops it
//! immediately so its [`WorkspaceCharge`] releases before the next merge.

use std::ops::ControlFlow;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::overlay::SeatShape;
use crate::pattern_walk::CandidateStream;

use super::degree_count::{
    DegreeAggTarget, MorselAggDegreePlan, ProvenHop, TerminalAggSink, TwoHopDegreePlan,
};
use super::kernels::matcher::Chain;
use super::kernels::program::NodeTarget;
use super::kernels::scan_stream;
use super::morsel_agg::{sync_group_charge, AggregateSink, SinkStorage};
use super::morsel_agg_types::{AggAccum, AggSpec};
use super::morsel_node_filter::PreparedNodeFilter;
use super::morsel_pipeline::PipelineRunner;
use super::parallel;
use super::parallel_budget::{self, PipelineEnds};
use super::pushdown::Residual;
use super::WalkTallies;

/// Owned worker-local aggregate state returned across `std::thread::scope` and
/// merged sequentially on the coordinator thread.
struct PartialSink {
    storage: SinkStorage,
    _group_charge: WorkspaceCharge,
    bindings: u64,
}

fn into_partial(sink: AggregateSink<'_>) -> PartialSink {
    PartialSink {
        storage: sink.storage,
        _group_charge: sink.group_charge,
        bindings: sink.bindings,
    }
}

fn merge_partial_sink(dst_sink: &mut AggregateSink<'_>, partial: PartialSink) -> Result<()> {
    let PartialSink {
        storage: src_storage,
        _group_charge,
        bindings,
    } = partial;
    dst_sink.bindings = dst_sink.bindings.saturating_add(bindings);
    let graph = dst_sink.graph;
    let agg_count = dst_sink.agg_specs.len();
    let retained = &mut dst_sink.group_retained;
    let charge = &mut dst_sink.group_charge;
    match (&mut dst_sink.storage, src_storage) {
        (SinkStorage::Ungrouped { accs: dst }, SinkStorage::Ungrouped { accs: src }) => {
            for (a, b) in dst.iter_mut().zip(src) {
                a.merge_from(b, retained, graph)?;
            }
        }
        (
            SinkStorage::SingleNode {
                groups: dst,
                node_order: dst_order,
                ..
            },
            SinkStorage::SingleNode {
                groups: mut src,
                node_order: src_order,
                ..
            },
        ) => {
            for node in src_order {
                let src_accs = src
                    .remove(&node)
                    .expect("node_order only records keys inserted into groups");
                if let Some(dst_accs) = dst.get_mut(&node) {
                    for (a, b) in dst_accs.iter_mut().zip(src_accs) {
                        a.merge_from(b, retained, graph)?;
                    }
                } else {
                    retained.add_single_node_landing(
                        graph,
                        SeatShape::of::<AggAccum>(agg_count),
                        0,
                    )?;
                    for acc in &src_accs {
                        acc.charge_moved_payload(retained, graph)?;
                    }
                    dst_order.push(node);
                    dst.insert(node, src_accs);
                }
            }
        }
        (SinkStorage::General { groups: dst }, SinkStorage::General { groups: src }) => {
            for (group_keys, (key_vals, src_accs)) in src {
                if let Some((_, dst_accs)) = dst.get_mut(&group_keys) {
                    for (a, b) in dst_accs.iter_mut().zip(src_accs) {
                        a.merge_from(b, retained, graph)?;
                    }
                } else {
                    retained.add_group_landing(
                        graph,
                        dst.len(),
                        &group_keys,
                        key_vals.len(),
                        SeatShape::of::<AggAccum>(agg_count),
                    )?;
                    for acc in &src_accs {
                        acc.charge_moved_payload(retained, graph)?;
                    }
                    dst.insert(group_keys, (key_vals, src_accs));
                }
            }
        }
        _ => unreachable!("merge_partial_sink called on mismatched SinkStorage variants"),
    }
    // `src_storage` has been drained and dropped; release the worker's
    // WorkspaceCharge before resizing the coordinator's charge so moved
    // groups are never double-charged under a tight pool.
    drop(_group_charge);
    sync_group_charge(retained, charge)?;
    Ok(())
}

/// Filter one bounded morsel of 1-hop anchors and record their `O(1)` degrees
/// under a single per-morsel `AdjReadGuards` acquisition.
fn eval_one_hop_degree_batch(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
    proven: &ProvenHop,
    tallies: &WalkTallies,
    deg_buf: &mut [(NodeId, u64); BATCH_ROWS],
    sink: &mut AggregateSink<'_>,
) -> Result<ControlFlow<()>> {
    ctx.graph.cancel_tick()?;
    let mut mask = SelectionMask::all_set(batch.len());
    filter.filter_batch(ctx, batch, &mut mask)?;
    if mask.count_ones(batch.len()) == 0 {
        return Ok(ControlFlow::Continue(()));
    }
    let mut count = 0usize;
    {
        let guards = ctx.graph.base().adj_read_guards();
        for idx in mask.iter_set(batch.len()) {
            let anchor = batch[idx];
            let deg = proven.degree_with_guards(&guards, anchor, tallies);
            if deg > 0 {
                deg_buf[count] = (anchor, deg);
                count += 1;
            }
        }
    }
    for &(anchor, deg) in &deg_buf[..count] {
        sink.record_node_count(anchor, u128::from(deg))?;
    }
    Ok(ControlFlow::Continue(()))
}

/// Filter one bounded morsel of 2-hop middle nodes and record their degree
/// products under a single per-morsel `AdjReadGuards` acquisition, deferring
/// rare self-loop-overlap nodes until after `guards` drops.
#[allow(clippy::too_many_arguments)]
fn eval_two_hop_degree_batch(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
    plan: &TwoHopDegreePlan,
    tallies: &WalkTallies,
    paths_buf: &mut [(NodeId, u128); BATCH_ROWS],
    slow_buf: &mut Vec<(NodeId, u64, u64)>,
    sink: &mut AggregateSink<'_>,
) -> Result<ControlFlow<()>> {
    ctx.graph.cancel_tick()?;
    let mut mask = SelectionMask::all_set(batch.len());
    filter.filter_batch(ctx, batch, &mut mask)?;
    if mask.count_ones(batch.len()) == 0 {
        return Ok(ControlFlow::Continue(()));
    }
    let mut count = 0usize;
    slow_buf.clear();
    {
        let guards = ctx.graph.base().adj_read_guards();
        for idx in mask.iter_set(batch.len()) {
            let mid = batch[idx];
            match plan.eval_middle_node_with_guards(&guards, mid, tallies) {
                Ok(0) => {}
                Ok(paths) => {
                    paths_buf[count] = (mid, paths);
                    count += 1;
                }
                Err((d1, d2)) => slow_buf.push((mid, d1, d2)),
            }
        }
    }
    for &(mid, paths) in &paths_buf[..count] {
        sink.record_node_count(mid, paths)?;
    }
    for &(mid, d1, d2) in slow_buf.iter() {
        let paths = plan.finish_self_loop_overlap(ctx.graph, mid, d1, d2, tallies)?;
        if paths > 0 {
            sink.record_node_count(mid, paths)?;
        }
    }
    Ok(ControlFlow::Continue(()))
}

fn open_anchor_stream(
    ctx: ExecCtx<'_>,
    bound_nodes: &[Option<NodeId>],
    slot: usize,
    target: &NodeTarget<'_>,
    residual: &Residual<'_>,
) -> Result<CandidateStream> {
    if let Some(id) = bound_nodes[slot] {
        Ok(CandidateStream::Ids(vec![id]))
    } else {
        scan_stream(ctx, target, residual)
    }
}

/// Start source for the unified `morsel_agg` execution ladder: either a
/// pre-resolved batch of slot-0 start `NodeId`s (carrying its own workspace
/// reservation) or a single entering row with its residual pushdown and
/// per-slot node bindings.
pub(super) enum StartSource<'a> {
    Batched {
        stream: CandidateStream,
        _charge: WorkspaceCharge,
    },
    SingleRow {
        residual: Residual<'a>,
        bound_nodes: &'a [Option<NodeId>],
    },
}

impl StartSource<'static> {
    pub(super) fn batched(starts: Vec<NodeId>, charge: WorkspaceCharge) -> Self {
        Self::Batched {
            stream: CandidateStream::Ids(starts),
            _charge: charge,
        }
    }
}

/// Unified `morsel_agg` execution ladder shared by single-row and batched
/// driving-table clauses: prove [`MorselAggDegreePlan`] → run degree plan
/// (resetting via `into_specs_and_drop` on concurrent-write invalidation) →
/// run general parallel/serial `PipelineRunner` over the same stream.
pub(super) fn run_starts_ladder<'a>(
    exec_ctx: ExecCtx<'a>,
    chain: &'a Chain<'a>,
    source: StartSource<'_>,
    mut sink: AggregateSink<'a>,
) -> Result<AggregateSink<'a>> {
    if let StartSource::Batched { stream, .. } = &source {
        if stream.is_empty() {
            return Ok(sink);
        }
    }
    let nslots = chain.hops.len() + 1;
    let can_parallel = sink.agg_specs.iter().all(AggSpec::is_parallel_mergeable)
        && parallel::can_run_parallel(exec_ctx.graph);

    let unbound;
    let (bound_nodes, bound_slots): (&[Option<NodeId>], Vec<bool>) = match &source {
        StartSource::Batched { .. } => {
            unbound = vec![None; nslots];
            let mut slots = vec![false; nslots];
            slots[0] = true;
            (&unbound, slots)
        }
        StartSource::SingleRow { bound_nodes, .. } => (
            *bound_nodes,
            bound_nodes.iter().map(Option::is_some).collect(),
        ),
    };

    let degree_plan = sink
        .agg_specs
        .iter()
        .all(AggSpec::is_pure_count)
        .then(|| MorselAggDegreePlan::prove(exec_ctx, chain, &sink, &bound_slots))
        .flatten();

    if let Some(plan) = degree_plan {
        let owned_stream;
        let stream = match &source {
            StartSource::Batched { stream, .. } => stream,
            StartSource::SingleRow {
                residual,
                bound_nodes,
            } => {
                let (slot, target) = plan.anchor(chain);
                owned_stream = open_anchor_stream(exec_ctx, bound_nodes, slot, target, residual)?;
                &owned_stream
            }
        };
        let valid = run_morsel_agg_degree_plan_on_stream(
            exec_ctx,
            chain,
            stream,
            bound_nodes,
            plan,
            can_parallel,
            &mut sink,
        )?;
        if valid {
            return Ok(sink);
        }
        let (key_specs, agg_specs) = sink.into_specs_and_drop();
        sink = AggregateSink::new(
            exec_ctx.graph,
            chain,
            exec_ctx.params,
            key_specs,
            agg_specs,
            nslots,
        )?;
    }

    let owned_stream;
    let stream = match &source {
        StartSource::Batched { stream, .. } => stream,
        StartSource::SingleRow {
            residual,
            bound_nodes,
        } => {
            owned_stream = open_anchor_stream(exec_ctx, bound_nodes, 0, &chain.start, residual)?;
            &owned_stream
        }
    };
    run_morsel_agg_general_on_stream(
        exec_ctx,
        chain,
        stream,
        bound_nodes,
        can_parallel,
        &mut sink,
    )?;
    Ok(sink)
}

/// Execute a proved [`MorselAggDegreePlan`] over `stream`, dispatching to
/// parallel workers when `can_parallel` is true and running the exact same
/// per-batch helper on the coordinator stream when serial or when
/// `run_stream_parallel` declines. Returns `Ok(true)` if the consistency proof
/// stayed valid, or `Ok(false)` if a concurrent write invalidated it.
fn run_morsel_agg_degree_plan_on_stream(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    stream: &CandidateStream,
    bound_nodes: &[Option<NodeId>],
    plan: MorselAggDegreePlan<'_>,
    can_parallel: bool,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    let hops = chain.hops.len();
    let nslots = hops + 1;
    let key_specs = sink.key_specs.clone();
    let agg_specs = sink.agg_specs.clone();
    let scratch_bytes = sink.scratch_bytes;
    let can_parallel_anchor = can_parallel && bound_nodes[plan.anchor(chain).0].is_none();

    match plan {
        MorselAggDegreePlan::OneHop {
            anchor_target,
            proven,
            ..
        } => {
            let per_worker = scratch_bytes.max(CHARGE_QUANTUM_BYTES);
            let n_anchors = parallel_budget::stream_estimated_len(stream, ctx.graph);
            let budget = parallel_budget::star_budget(n_anchors, 1);
            let ran = if can_parallel_anchor {
                parallel::run_stream_parallel(
                    ctx,
                    stream,
                    budget,
                    per_worker,
                    (),
                    |worker_ctx, source| {
                        let mut filter = PreparedNodeFilter::prepare(worker_ctx, anchor_target)?;
                        let mut worker_sink = AggregateSink::new(
                            worker_ctx.graph,
                            chain,
                            worker_ctx.params,
                            key_specs.clone(),
                            agg_specs.clone(),
                            nslots,
                        )?;
                        let tallies = WalkTallies::default();
                        let mut deg_buf = [(0 as NodeId, 0u64); BATCH_ROWS];
                        source.for_each_batch(worker_ctx.graph, |batch| {
                            eval_one_hop_degree_batch(
                                worker_ctx,
                                batch,
                                &mut filter,
                                &proven,
                                &tallies,
                                &mut deg_buf,
                                &mut worker_sink,
                            )
                        })?;
                        drop(tallies);
                        Ok(into_partial(worker_sink))
                    },
                    |_, partial| merge_partial_sink(sink, partial),
                )?
            } else {
                None
            };
            if ran.is_none() {
                let mut filter = PreparedNodeFilter::prepare(ctx, anchor_target)?;
                let tallies = WalkTallies::default();
                let mut deg_buf = [(0 as NodeId, 0u64); BATCH_ROWS];
                stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
                    eval_one_hop_degree_batch(
                        ctx,
                        batch,
                        &mut filter,
                        &proven,
                        &tallies,
                        &mut deg_buf,
                        sink,
                    )
                })?;
            }
            Ok(proven.is_still_valid(ctx.graph))
        }
        MorselAggDegreePlan::TwoHop {
            middle_target,
            plan,
        } => {
            let per_worker = scratch_bytes.max(CHARGE_QUANTUM_BYTES);
            let n_middles = parallel_budget::stream_estimated_len(stream, ctx.graph);
            let budget = parallel_budget::star_budget(n_middles, 2);
            let ran = if can_parallel_anchor {
                parallel::run_stream_parallel(
                    ctx,
                    stream,
                    budget,
                    per_worker,
                    (),
                    |worker_ctx, source| {
                        let mut filter = PreparedNodeFilter::prepare(worker_ctx, middle_target)?;
                        let mut worker_sink = AggregateSink::new(
                            worker_ctx.graph,
                            chain,
                            worker_ctx.params,
                            key_specs.clone(),
                            agg_specs.clone(),
                            nslots,
                        )?;
                        let tallies = WalkTallies::default();
                        let mut paths_buf = [(0 as NodeId, 0u128); BATCH_ROWS];
                        let mut slow_buf = Vec::new();
                        source.for_each_batch(worker_ctx.graph, |batch| {
                            eval_two_hop_degree_batch(
                                worker_ctx,
                                batch,
                                &mut filter,
                                &plan,
                                &tallies,
                                &mut paths_buf,
                                &mut slow_buf,
                                &mut worker_sink,
                            )
                        })?;
                        drop(tallies);
                        Ok(into_partial(worker_sink))
                    },
                    |_, partial| merge_partial_sink(sink, partial),
                )?
            } else {
                None
            };
            if ran.is_none() {
                let mut filter = PreparedNodeFilter::prepare(ctx, middle_target)?;
                let tallies = WalkTallies::default();
                let mut paths_buf = [(0 as NodeId, 0u128); BATCH_ROWS];
                let mut slow_buf = Vec::new();
                stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
                    eval_two_hop_degree_batch(
                        ctx,
                        batch,
                        &mut filter,
                        &plan,
                        &tallies,
                        &mut paths_buf,
                        &mut slow_buf,
                        sink,
                    )
                })?;
            }
            Ok(plan.is_still_valid(ctx.graph))
        }
        MorselAggDegreePlan::Terminal {
            prefix_len,
            terminal,
        } => {
            if stream.is_empty() {
                return Ok(true);
            }
            let per_worker = (PipelineRunner::total_stage_bytes(prefix_len, false) as u64)
                .saturating_add(scratch_bytes);
            let n_starts = parallel_budget::stream_estimated_len(stream, ctx.graph);
            let budget = parallel_budget::pipeline_budget(
                ctx.graph,
                n_starts,
                &chain.hops[..prefix_len],
                PipelineEnds::TerminalFolded,
            );
            let ran = if can_parallel_anchor {
                parallel::run_stream_parallel(
                    ctx,
                    stream,
                    budget,
                    per_worker,
                    (),
                    |worker_ctx, source| {
                        let mut runner = PipelineRunner::new_prefix(worker_ctx, chain, prefix_len)?;
                        let mut start_filter =
                            PreparedNodeFilter::prepare(worker_ctx, &chain.start)?;
                        let mut worker_sink = AggregateSink::new(
                            worker_ctx.graph,
                            chain,
                            worker_ctx.params,
                            key_specs.clone(),
                            agg_specs.clone(),
                            nslots,
                        )?;
                        let mut agg_sink = TerminalAggSink::new(
                            &mut worker_sink,
                            &terminal,
                            &chain.hops[..prefix_len],
                            &bound_nodes[..hops],
                        );
                        source.for_each_batch(worker_ctx.graph, |batch| {
                            worker_ctx.graph.cancel_tick()?;
                            runner.execute_batch(batch, &mut start_filter, None, &mut agg_sink)?;
                            Ok(ControlFlow::Continue(()))
                        })?;
                        drop(agg_sink);
                        drop(runner);
                        Ok(into_partial(worker_sink))
                    },
                    |_, partial| merge_partial_sink(sink, partial),
                )?
            } else {
                None
            };
            if ran.is_none() {
                let mut runner = PipelineRunner::new_prefix(ctx, chain, prefix_len)?;
                let mut agg_sink = TerminalAggSink::new(
                    sink,
                    &terminal,
                    &chain.hops[..prefix_len],
                    &bound_nodes[..hops],
                );
                runner.execute_stream(stream, &chain.start, None, &mut agg_sink)?;
            }
            Ok(terminal.is_still_valid(ctx.graph))
        }
    }
}

/// Attempt parallel execution of the general `PipelineRunner` + `AggregateSink`
/// path over `stream`. `can_parallel` is computed once by the caller.
fn run_morsel_agg_general_on_stream(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    stream: &CandidateStream,
    bound_nodes: &[Option<NodeId>],
    can_parallel: bool,
    sink: &mut AggregateSink<'_>,
) -> Result<()> {
    if stream.is_empty() {
        return Ok(());
    }
    let hops = chain.hops.len();
    let nslots = hops + 1;
    let key_specs = sink.key_specs.clone();
    let agg_specs = sink.agg_specs.clone();
    let ran = if can_parallel && bound_nodes[0].is_none() {
        let n_starts = parallel_budget::stream_estimated_len(stream, ctx.graph);
        let budget =
            parallel_budget::pipeline_budget(ctx.graph, n_starts, &chain.hops, PipelineEnds::Plain);
        let per_worker = (PipelineRunner::total_stage_bytes(hops, false) as u64)
            .saturating_add(sink.scratch_bytes);
        parallel::run_stream_parallel(
            ctx,
            stream,
            budget,
            per_worker,
            (),
            |worker_ctx, source| {
                let mut runner = PipelineRunner::new(worker_ctx, chain)?;
                let mut start_filter = PreparedNodeFilter::prepare(worker_ctx, &chain.start)?;
                let mut worker_sink = AggregateSink::new(
                    worker_ctx.graph,
                    chain,
                    worker_ctx.params,
                    key_specs.clone(),
                    agg_specs.clone(),
                    nslots,
                )?;
                worker_sink.set_bound_nodes(bound_nodes.to_vec());
                source.for_each_batch(worker_ctx.graph, |batch| {
                    worker_ctx.graph.cancel_tick()?;
                    runner.execute_batch(batch, &mut start_filter, None, &mut worker_sink)?;
                    Ok(ControlFlow::Continue(()))
                })?;
                drop(runner);
                Ok(into_partial(worker_sink))
            },
            |_, partial| merge_partial_sink(sink, partial),
        )?
    } else {
        None
    };
    if ran.is_none() {
        let mut runner = PipelineRunner::new(ctx, chain)?;
        sink.set_bound_nodes(bound_nodes.to_vec());
        runner.execute_stream(stream, &chain.start, None, sink)?;
    }
    Ok(())
}

/// Bounded top-k accumulator over `(degree, NodeId)` pairs for `OneHop`
/// degree scans with `ORDER BY count(*) DESC|ASC LIMIT k`.
struct DegreeTopK {
    descending: bool,
    window: usize,
    entries: Vec<(u64, NodeId)>,
    bindings: u64,
    declined: bool,
}

impl DegreeTopK {
    fn new(descending: bool, window: usize) -> Self {
        Self {
            descending,
            window,
            entries: Vec::with_capacity(window.saturating_add(1)),
            bindings: 0,
            declined: false,
        }
    }

    /// True when `a` ranks strictly ahead of `b` under `self.descending`.
    #[inline]
    fn better(&self, a: (u64, NodeId), b: (u64, NodeId)) -> bool {
        if self.descending {
            a.0 > b.0
        } else {
            a.0 < b.0
        }
    }

    #[inline]
    fn push(&mut self, deg: u64, node: NodeId) {
        self.bindings = self.bindings.saturating_add(deg);
        let cand = (deg, node);
        if self.entries.len() < self.window {
            self.entries.push(cand);
            if self.entries.len() == self.window {
                self.sort_worst_last();
            }
            return;
        }
        if let Some(&worst) = self.entries.last() {
            if self.better(cand, worst) {
                *self.entries.last_mut().expect("window > 0") = cand;
                self.sort_worst_last();
            }
        }
    }

    #[inline]
    fn sort_worst_last(&mut self) {
        if self.descending {
            self.entries
                .sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        } else {
            self.entries.sort_unstable_by_key(|a| a.0);
        }
    }

    fn merge_from(&mut self, other: Self) {
        if other.declined {
            self.declined = true;
            return;
        }
        self.bindings = self.bindings.saturating_add(other.bindings);
        if self.declined {
            return;
        }
        for (deg, node) in other.entries {
            if self.entries.len() < self.window {
                self.entries.push((deg, node));
            } else {
                self.sort_worst_last();
                if let Some(&worst) = self.entries.last() {
                    if self.better((deg, node), worst) {
                        *self.entries.last_mut().expect("window > 0") = (deg, node);
                    }
                }
            }
        }
        self.sort_worst_last();
    }
}

/// Evaluate one morsel of 1-hop anchors directly into a bounded [`DegreeTopK`]
/// without allocating per-node hash-table groups or fetching key properties.
fn eval_one_hop_top_k_batch(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
    proven: &ProvenHop,
    uniqueness: &super::morsel_agg_single_node::KeyUniqueness,
    tallies: &WalkTallies,
    acc: &mut DegreeTopK,
) -> Result<ControlFlow<()>> {
    ctx.graph.cancel_tick()?;
    let mut mask = SelectionMask::all_set(batch.len());
    filter.filter_batch(ctx, batch, &mut mask)?;
    let active = mask.count_ones(batch.len());
    if active == 0 {
        return Ok(ControlFlow::Continue(()));
    }
    if let super::morsel_agg_single_node::KeyUniqueness::IfNonNull(prop) = uniqueness {
        if !ctx.graph.all_masked_prop_non_null(batch, &mask, prop) {
            acc.declined = true;
            return Ok(ControlFlow::Break(()));
        }
    }
    let guards = ctx.graph.base().adj_read_guards();
    for idx in mask.iter_set(batch.len()) {
        let anchor = batch[idx];
        let deg = proven.degree_with_guards(&guards, anchor, tallies);
        if deg > 0 {
            acc.push(deg, anchor);
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// Bounded top-k shortcut for `MorselAggDegreePlan::OneHop` with a proven
/// unique `SingleNode` key and `ORDER BY count(*) DESC|ASC LIMIT k`.
/// Returns `Ok(true)` when answered directly into `sink` (with at most
/// `window` surviving nodes), or `Ok(false)` to fall back to the full
/// `MorselAggDegreePlan::OneHop` path.
/// Inline group key avoiding per-group `Vec<GroupKey>` heap allocations for
/// 1- and 2-column `SingleNode` property groupings.
#[derive(PartialEq, Eq, Hash)]
enum CompactGroupKey {
    One(crate::group_key::GroupKey),
    Two(crate::group_key::GroupKey, crate::group_key::GroupKey),
    Many(Vec<crate::group_key::GroupKey>),
}

/// Unconstrained `OneHop` top-k shortcut: collects `(NodeId, deg)` in parallel
/// without allocating per-node `Vec<AggAccum>` hash buckets, merges by
/// [`CompactGroupKey`] into `(rep_node, total_deg)` (zero `Vec<Value>` /
/// `Vec<AggAccum>` / `Row` allocations for non-winning groups), and selects
/// only the top-`window` groups into `sink`.
#[allow(clippy::too_many_arguments)]
fn try_run_one_hop_degree_top_k_unconstrained(
    ctx: ExecCtx<'_>,
    anchor_target: &super::kernels::program::NodeTarget<'_>,
    proven: &ProvenHop,
    residual: &Residual<'_>,
    descending: bool,
    window: usize,
    allow_parallel: bool,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    if !sink
        .key_specs
        .iter()
        .all(|k| matches!(k, super::morsel_agg_types::KeySpec::NodeProp(_, _)))
    {
        return Ok(false);
    }
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let est_bytes = (n_anchors as u64)
        .saturating_mul(std::mem::size_of::<(NodeId, u64)>() as u64)
        .saturating_mul(4);
    let Some(_charge) = WorkspaceCharge::try_retain_with(|| est_bytes) else {
        return Ok(false);
    };

    let budget = parallel_budget::star_budget(n_anchors, 1);
    let per_worker = CHARGE_QUANTUM_BYTES;
    let collect_batch = |worker_ctx: ExecCtx<'_>,
                         batch: &[NodeId],
                         filter: &mut PreparedNodeFilter<'_>,
                         tallies: &WalkTallies,
                         out: &mut Vec<(NodeId, u64)>,
                         bindings: &mut u64|
     -> Result<ControlFlow<()>> {
        worker_ctx.graph.cancel_tick()?;
        let mut mask = SelectionMask::all_set(batch.len());
        filter.filter_batch(worker_ctx, batch, &mut mask)?;
        if mask.count_ones(batch.len()) == 0 {
            return Ok(ControlFlow::Continue(()));
        }
        let guards = worker_ctx.graph.base().adj_read_guards();
        for idx in mask.iter_set(batch.len()) {
            let anchor = batch[idx];
            let deg = proven.degree_with_guards(&guards, anchor, tallies);
            if deg > 0 {
                *bindings = bindings.saturating_add(deg);
                out.push((anchor, deg));
            }
        }
        Ok(ControlFlow::Continue(()))
    };

    let (all_pairs, total_bindings) = if allow_parallel {
        if let Some(merged) = parallel::run_stream_parallel(
            ctx,
            &stream,
            budget,
            per_worker,
            (Vec::<(NodeId, u64)>::new(), 0u64),
            |worker_ctx, source| {
                let mut filter = PreparedNodeFilter::prepare(worker_ctx, anchor_target)?;
                let tallies = WalkTallies::default();
                let mut out = Vec::new();
                let mut bindings = 0u64;
                source.for_each_batch(worker_ctx.graph, |batch| {
                    collect_batch(
                        worker_ctx,
                        batch,
                        &mut filter,
                        &tallies,
                        &mut out,
                        &mut bindings,
                    )
                })?;
                Ok((out, bindings))
            },
            |(dst, dst_b), (mut src, src_b)| {
                *dst_b = dst_b.saturating_add(src_b);
                if dst.is_empty() {
                    *dst = src;
                } else {
                    dst.append(&mut src);
                }
                Ok(())
            },
        )? {
            merged
        } else {
            let mut filter = PreparedNodeFilter::prepare(ctx, anchor_target)?;
            let tallies = WalkTallies::default();
            let mut out = Vec::with_capacity(n_anchors.min(131_072));
            let mut bindings = 0u64;
            stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
                collect_batch(ctx, batch, &mut filter, &tallies, &mut out, &mut bindings)
            })?;
            (out, bindings)
        }
    } else {
        let mut filter = PreparedNodeFilter::prepare(ctx, anchor_target)?;
        let tallies = WalkTallies::default();
        let mut out = Vec::with_capacity(n_anchors.min(131_072));
        let mut bindings = 0u64;
        stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
            collect_batch(ctx, batch, &mut filter, &tallies, &mut out, &mut bindings)
        })?;
        (out, bindings)
    };

    if !proven.is_still_valid(ctx.graph) {
        return Ok(false);
    }

    let k_len = sink.key_specs.len();
    let mut prop_bufs: Vec<Vec<Option<relate_core::Value>>> =
        (0..k_len).map(|_| vec![None; BATCH_ROWS]).collect();
    let mut id_buf = Vec::with_capacity(BATCH_ROWS);
    let mut groups: std::collections::HashMap<CompactGroupKey, (NodeId, u64)> =
        std::collections::HashMap::with_capacity(all_pairs.len());

    for chunk in all_pairs.chunks(BATCH_ROWS) {
        ctx.graph.cancel_tick()?;
        id_buf.clear();
        id_buf.extend(chunk.iter().map(|&(id, _)| id));
        for (k_idx, spec) in sink.key_specs.iter().enumerate() {
            if let super::morsel_agg_types::KeySpec::NodeProp(_, prop) = spec {
                ctx.graph
                    .node_prop_batch(&id_buf, prop, &mut prop_bufs[k_idx][..chunk.len()]);
            }
        }
        for (i, &(node_id, deg)) in chunk.iter().enumerate() {
            let key = match k_len {
                1 => {
                    let v0 = prop_bufs[0][i].take().unwrap_or(relate_core::Value::Null);
                    CompactGroupKey::One(crate::group_key::GroupKey::new(&v0))
                }
                2 => {
                    let v0 = prop_bufs[0][i].take().unwrap_or(relate_core::Value::Null);
                    let v1 = prop_bufs[1][i].take().unwrap_or(relate_core::Value::Null);
                    CompactGroupKey::Two(
                        crate::group_key::GroupKey::new(&v0),
                        crate::group_key::GroupKey::new(&v1),
                    )
                }
                _ => {
                    let mut ks = Vec::with_capacity(k_len);
                    for buf in &mut prop_bufs {
                        let v = buf[i].take().unwrap_or(relate_core::Value::Null);
                        ks.push(crate::group_key::GroupKey::new(&v));
                    }
                    CompactGroupKey::Many(ks)
                }
            };
            groups
                .entry(key)
                .and_modify(|(_, sum)| *sum = sum.saturating_add(deg))
                .or_insert((node_id, deg));
        }
    }

    let mut top = DegreeTopK::new(descending, window);
    for (_, (rep_node, total_deg)) in groups {
        top.push(total_deg, rep_node);
    }
    for (deg, node) in top.entries {
        sink.record_node_count(node, u128::from(deg))?;
    }
    sink.bindings = total_bindings;
    sink.mark_single_node_unique();
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_run_one_hop_degree_top_k(
    ctx: ExecCtx<'_>,
    anchor_target: &super::kernels::program::NodeTarget<'_>,
    proven: &ProvenHop,
    residual: &Residual<'_>,
    uniqueness: &super::morsel_agg_single_node::KeyUniqueness,
    descending: bool,
    window: usize,
    allow_parallel: bool,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    if matches!(
        uniqueness,
        super::morsel_agg_single_node::KeyUniqueness::None
    ) {
        return try_run_one_hop_degree_top_k_unconstrained(
            ctx,
            anchor_target,
            proven,
            residual,
            descending,
            window,
            allow_parallel,
            sink,
        );
    }
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let budget = parallel_budget::star_budget(n_anchors, 1);
    let per_worker = (window.saturating_add(1) * std::mem::size_of::<(u64, NodeId)>()) as u64;
    let combined = if allow_parallel {
        if let Some(merged) = parallel::run_stream_parallel(
            ctx,
            &stream,
            budget,
            per_worker,
            DegreeTopK::new(descending, window),
            |worker_ctx, source| {
                let mut filter = PreparedNodeFilter::prepare(worker_ctx, anchor_target)?;
                let tallies = WalkTallies::default();
                let mut acc = DegreeTopK::new(descending, window);
                source.for_each_batch(worker_ctx.graph, |batch| {
                    eval_one_hop_top_k_batch(
                        worker_ctx,
                        batch,
                        &mut filter,
                        proven,
                        uniqueness,
                        &tallies,
                        &mut acc,
                    )
                })?;
                Ok(acc)
            },
            |dst, src| {
                dst.merge_from(src);
                Ok(())
            },
        )? {
            merged
        } else {
            let mut filter = PreparedNodeFilter::prepare(ctx, anchor_target)?;
            let tallies = WalkTallies::default();
            let mut acc = DegreeTopK::new(descending, window);
            stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
                eval_one_hop_top_k_batch(
                    ctx,
                    batch,
                    &mut filter,
                    proven,
                    uniqueness,
                    &tallies,
                    &mut acc,
                )
            })?;
            acc
        }
    } else {
        let mut filter = PreparedNodeFilter::prepare(ctx, anchor_target)?;
        let tallies = WalkTallies::default();
        let mut acc = DegreeTopK::new(descending, window);
        stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
            eval_one_hop_top_k_batch(
                ctx,
                batch,
                &mut filter,
                proven,
                uniqueness,
                &tallies,
                &mut acc,
            )
        })?;
        acc
    };

    if combined.declined || !proven.is_still_valid(ctx.graph) {
        return Ok(false);
    }
    for (deg, node) in combined.entries {
        sink.record_node_count(node, u128::from(deg))?;
    }
    sink.bindings = combined.bindings;
    sink.mark_single_node_unique();
    Ok(true)
}
