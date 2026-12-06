//! Parallel morsel-driven execution for grouped and ungrouped `morsel_agg`
//! (Wave 6B-2).
//!
//! Each scoped worker owns a local [`AggregateSink`] (charging the shared
//! coordinator [`relate_core::tokens::TokenLedger`] via `WorkerLedgerGuard`)
//! and returns an owned [`PartialSink`]. The coordinator merges each
//! `PartialSink` sequentially via [`AggAccum::merge_from`] and drops it
//! immediately so its [`WorkspaceCharge`] releases before the next merge.

use std::ops::ControlFlow;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result, Value};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::group_key::GroupKey;
use crate::overlay::SeatShape;

use super::degree_count::{
    self, AggGroupMode, DegreeAggTarget, DegreeCountOutcome, ProvenHop, TerminalAggSink,
    TerminalHopCount, TwoHopDegreePlan,
};
use super::kernels::matcher::Chain;
use super::kernels::scan_stream;
use super::morsel_agg::{sync_group_charge, AggregateSink, SinkStorage};
use super::morsel_agg_types::{AggAccum, AggSpec};
use super::morsel_pipeline::{PipelineRunner, PreparedNodeFilter};
use super::parallel::{self, MorselWorkHint};
use super::pushdown::Residual;
use super::WalkTallies;

/// Owned worker-local aggregate state returned across `std::thread::scope` and
/// merged sequentially on the coordinator thread.
struct PartialSink {
    storage: SinkStorage,
    _group_charge: WorkspaceCharge,
}

fn into_partial(sink: AggregateSink<'_>) -> PartialSink {
    PartialSink {
        storage: sink.storage,
        _group_charge: sink.group_charge,
    }
}

fn merge_partial_sink(dst_sink: &mut AggregateSink<'_>, partial: PartialSink) -> Result<()> {
    let PartialSink {
        storage: src_storage,
        _group_charge,
    } = partial;
    let graph = dst_sink.graph;
    let agg_count = dst_sink.agg_specs.len();
    let retained = &mut dst_sink.group_retained;
    let charge = &mut dst_sink.group_charge;
    match (&mut dst_sink.storage, src_storage) {
        (SinkStorage::Ungrouped { accs: dst }, SinkStorage::Ungrouped { accs: src }) => {
            for (a, b) in dst.iter_mut().zip(src) {
                a.merge_from(b, retained, graph)?;
            }
            sync_group_charge(retained, charge)?;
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
                    let key = [GroupKey::new(&Value::Int(node))];
                    retained.add_group_landing(
                        graph,
                        dst.len(),
                        &key,
                        1,
                        SeatShape::of::<AggAccum>(agg_count),
                    )?;
                    for acc in &src_accs {
                        acc.charge_moved_payload(retained, graph)?;
                    }
                    dst_order.push(node);
                    dst.insert(node, src_accs);
                }
                sync_group_charge(retained, charge)?;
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
                sync_group_charge(retained, charge)?;
            }
        }
        _ => unreachable!("merge_partial_sink called on mismatched SinkStorage variants"),
    }
    drop(_group_charge);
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

/// Attempt parallel morsel execution for a single entering row whose
/// aggregates are all [`AggSpec::is_parallel_mergeable`].
///
/// Covers:
/// 1. 1-hop degree count
/// 2. 2-hop degree-product count
/// 3. Terminal-hop degree short-circuit
/// 4. General `PipelineRunner` + `AggregateSink`
pub(super) fn try_fold_morsel_agg_parallel(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    residual: &Residual<'_>,
    bound_nodes: &[Option<NodeId>],
    sink: &mut AggregateSink<'_>,
) -> Result<DegreeCountOutcome> {
    if !parallel::can_run_parallel(ctx.graph) {
        return Ok(DegreeCountOutcome::Declined);
    }

    let hops = chain.hops.len();
    let nslots = hops + 1;
    let key_specs = sink.key_specs.clone();
    let agg_specs = sink.agg_specs.clone();
    let scratch_bytes = sink.scratch_bytes;
    let pure_count = agg_specs.iter().all(AggSpec::is_pure_count);

    // 1. 1-hop grouped or ungrouped degree count.
    if pure_count {
        if let Some((anchor_slot, anchor_target, proven)) =
            degree_count::prove_one_hop_agg_anchor(ctx, chain, sink.group_mode(), bound_nodes)
        {
            if bound_nodes[anchor_slot].is_none() {
                let stream = scan_stream(ctx, anchor_target, residual)?;
                let per_worker = scratch_bytes.max(CHARGE_QUANTUM_BYTES);
                let ran = parallel::run_stream_parallel(
                    ctx,
                    &stream,
                    MorselWorkHint::CHEAP,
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
                )?;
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
                return Ok(if proven.is_still_valid(ctx.graph) {
                    DegreeCountOutcome::Done
                } else {
                    DegreeCountOutcome::Invalidated
                });
            }
        }

        // 2. 2-hop middle-grouped or ungrouped degree-product count.
        if hops == 2
            && matches!(
                sink.group_mode(),
                AggGroupMode::Ungrouped | AggGroupMode::SingleNode(1)
            )
            && bound_nodes[0].is_none()
            && bound_nodes[1].is_none()
            && bound_nodes[2].is_none()
        {
            if let Some(plan) = TwoHopDegreePlan::prove(ctx, chain) {
                let middle_target = &chain.hops[0].target;
                let stream = scan_stream(ctx, middle_target, residual)?;
                let per_worker = scratch_bytes.max(CHARGE_QUANTUM_BYTES);
                let ran = parallel::run_stream_parallel(
                    ctx,
                    &stream,
                    MorselWorkHint::CHEAP,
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
                )?;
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
                return Ok(if plan.is_still_valid(ctx.graph) {
                    DegreeCountOutcome::Done
                } else {
                    DegreeCountOutcome::Invalidated
                });
            }
        }

        // 3. Terminal-hop degree short-circuit for k >= 2 chains.
        if hops >= 2
            && bound_nodes[0].is_none()
            && bound_nodes[hops].is_none()
            && !sink.key_uses_slot(hops, hops - 1)
        {
            if let Some(terminal) = TerminalHopCount::prove(ctx, chain) {
                let prefix_len = hops - 1;
                let stream = scan_stream(ctx, &chain.start, residual)?;
                if stream.is_empty() {
                    return Ok(DegreeCountOutcome::Done);
                }
                let per_worker = (PipelineRunner::total_stage_bytes(prefix_len, false) as u64)
                    .saturating_add(scratch_bytes);
                let ran = parallel::run_stream_parallel(
                    ctx,
                    &stream,
                    MorselWorkHint::MULTI_HOP,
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
                )?;
                if ran.is_none() {
                    let mut runner = PipelineRunner::new_prefix(ctx, chain, prefix_len)?;
                    let mut agg_sink = TerminalAggSink::new(
                        sink,
                        &terminal,
                        &chain.hops[..prefix_len],
                        &bound_nodes[..hops],
                    );
                    runner.execute_stream(&stream, &chain.start, None, &mut agg_sink)?;
                }
                return Ok(if terminal.is_still_valid(ctx.graph) {
                    DegreeCountOutcome::Done
                } else {
                    DegreeCountOutcome::Invalidated
                });
            }
        }
    }

    // 4. General PipelineRunner + AggregateSink.
    if bound_nodes[0].is_some() {
        return Ok(DegreeCountOutcome::Declined);
    }
    let stream = scan_stream(ctx, &chain.start, residual)?;
    if stream.is_empty() {
        return Ok(DegreeCountOutcome::Done);
    }
    let hint = if hops >= 2 {
        MorselWorkHint::MULTI_HOP
    } else {
        MorselWorkHint::CHEAP
    };
    let per_worker =
        (PipelineRunner::total_stage_bytes(hops, false) as u64).saturating_add(scratch_bytes);
    let ran = parallel::run_stream_parallel(
        ctx,
        &stream,
        hint,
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
    )?;
    if ran.is_none() {
        let mut runner = PipelineRunner::new(ctx, chain)?;
        sink.set_bound_nodes(bound_nodes.to_vec());
        runner.execute_stream(&stream, &chain.start, None, sink)?;
    }
    Ok(DegreeCountOutcome::Done)
}
