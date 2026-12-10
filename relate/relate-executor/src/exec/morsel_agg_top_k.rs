//! Bounded top-k degree-scan shortcuts for `OneHop` `SingleNode` pure-count
//! queries (`ORDER BY count(*) ASC|DESC [SKIP s] LIMIT l`).

use std::ops::ControlFlow;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result, Value};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::group_key::GroupKey;
use crate::overlay::SeatShape;

use super::agg_fold::SingleOrderTopK;
use super::degree_count::ProvenHop;
use super::kernels::program::NodeTarget;
use super::kernels::scan_stream;
use super::morsel_agg::{AggregateSink, GroupChargeCadence};
use super::morsel_agg_parallel::{for_each_admitted_anchor_degree, AnchorBatchOutcome};
use super::morsel_agg_single_node::KeyUniqueness;
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;
use super::pushdown::Residual;
use super::top_k::ScoredTopK;
use super::WalkTallies;

/// Per-worker bounded top-k state over `(degree, NodeId)` pairs.
struct DegreeTopKState {
    top: ScoredTopK<NodeId>,
    bindings: u64,
    declined: bool,
}

impl DegreeTopKState {
    fn new(top_k: SingleOrderTopK) -> Self {
        Self {
            top: ScoredTopK::new(top_k.window, top_k.order),
            bindings: 0,
            declined: false,
        }
    }

    fn merge_from(&mut self, other: Self) {
        if self.declined || other.declined {
            self.declined = true;
            return;
        }
        self.bindings = self.bindings.saturating_add(other.bindings);
        self.top.merge_from(other.top);
    }
}

fn finish_top_k_into_sink(
    sink: &mut AggregateSink<'_>,
    top: ScoredTopK<NodeId>,
    bindings: u64,
) -> Result<()> {
    sink.finish_precounted_single_node(
        top.into_sorted_entries()
            .into_iter()
            .map(|(deg, node)| (node, deg)),
        bindings,
    )
}

/// Merge `(NodeId, deg)` pairs by `Vec<GroupKey>` into a charged ordered
/// [`IndexMap`] storing `(rep_node, total_deg)` (zero `Vec<Value>` /
/// `Vec<AggAccum>` / `Row` allocations for non-winning groups) and populate
/// `sink` with only the top-`top_k.window` winning groups.
fn land_pairs_into_grouped_top_k(
    ctx: ExecCtx<'_>,
    all_pairs: &[(NodeId, u64)],
    total_bindings: u64,
    top_k: SingleOrderTopK,
    sink: &mut AggregateSink<'_>,
) -> Result<()> {
    let mut top = ScoredTopK::new(top_k.window, top_k.order);
    {
        let props = sink
            .node_prop_keys()
            .expect("land_pairs_into_grouped_top_k requires all-NodeProp keys");
        let k_len = props.len();
        let mut prop_bufs: Vec<Vec<Option<Value>>> =
            (0..k_len).map(|_| vec![None; BATCH_ROWS]).collect();
        let mut id_buf = Vec::with_capacity(BATCH_ROWS);
        let mut groups: IndexMap<Vec<GroupKey>, (NodeId, u64)> =
            IndexMap::with_capacity(all_pairs.len());
        let mut retained = ctx.graph.retain_bytes(0)?;
        let mut group_charge = WorkspaceCharge::retain_with(|| retained.total())?;
        let seat = SeatShape::of::<(NodeId, u64)>(1);
        let mut cadence = GroupChargeCadence::default();

        for chunk in all_pairs.chunks(BATCH_ROWS) {
            ctx.graph.cancel_tick()?;
            id_buf.clear();
            id_buf.extend(chunk.iter().map(|&(id, _)| id));
            for (prop, buf) in props.iter().zip(&mut prop_bufs) {
                ctx.graph
                    .node_prop_batch(&id_buf, prop, &mut buf[..chunk.len()]);
            }
            for (i, &(node_id, deg)) in chunk.iter().enumerate() {
                let mut key = Vec::with_capacity(k_len);
                for buf in &mut prop_bufs {
                    let v = buf[i].take().unwrap_or(Value::Null);
                    key.push(GroupKey::new(&v));
                }
                let map_slots = groups.len();
                match groups.entry(key) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().1 = entry.get().1.saturating_add(deg);
                    }
                    Entry::Vacant(entry) => {
                        retained.add_group_landing(ctx.graph, map_slots, entry.key(), 0, seat)?;
                        entry.insert((node_id, deg));
                    }
                }
                cadence.tick(&retained, &mut group_charge)?;
            }
        }
        cadence.flush(&retained, &mut group_charge)?;

        for (_, (rep_node, total_deg)) in groups {
            top.offer(total_deg, rep_node);
        }
    }
    finish_top_k_into_sink(sink, top, total_bindings)
}

/// Unconstrained `OneHop` top-k shortcut: collects `(NodeId, deg)` in parallel
/// without allocating per-node `Vec<AggAccum>` hash buckets, then delegates to
/// [`land_pairs_into_grouped_top_k`].
fn try_run_one_hop_degree_top_k_unconstrained(
    ctx: ExecCtx<'_>,
    anchor_target: &NodeTarget<'_>,
    proven: &ProvenHop,
    residual: &Residual<'_>,
    top_k: SingleOrderTopK,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    let Some(k_len) = sink.node_prop_keys().map(|keys| keys.len()) else {
        return Ok(false);
    };
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let pairs_bytes = crate::workspace::buffer_bytes_saturating(
        n_anchors,
        std::mem::size_of::<(NodeId, u64)>() as u64,
    );
    let prop_buf_bytes =
        crate::workspace::value_buffer_bytes(BATCH_ROWS).saturating_mul(k_len as u64);
    let Some(_buf_charge) =
        WorkspaceCharge::try_retain_with(|| pairs_bytes.saturating_add(prop_buf_bytes))
    else {
        return Ok(false);
    };

    let budget = parallel_budget::star_budget(n_anchors, 1);
    let (all_pairs, total_bindings) = if let Some(merged) = parallel::run_stream_parallel(
        ctx,
        &stream,
        budget,
        CHARGE_QUANTUM_BYTES,
        (Vec::<(NodeId, u64)>::new(), 0u64),
        |worker_ctx, source| {
            let mut filter = PreparedNodeFilter::prepare(worker_ctx, anchor_target)?;
            let tallies = WalkTallies::default();
            let mut out = Vec::new();
            let mut bindings = 0u64;
            source.for_each_batch(worker_ctx.graph, |batch| {
                let outcome = for_each_admitted_anchor_degree(
                    worker_ctx,
                    batch,
                    &mut filter,
                    proven,
                    &tallies,
                    None,
                    |anchor, deg| {
                        bindings = bindings.saturating_add(deg);
                        out.push((anchor, deg));
                    },
                )?;
                debug_assert!(matches!(outcome, AnchorBatchOutcome::Admitted));
                Ok(ControlFlow::Continue(()))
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
            let outcome = for_each_admitted_anchor_degree(
                ctx,
                batch,
                &mut filter,
                proven,
                &tallies,
                None,
                |anchor, deg| {
                    bindings = bindings.saturating_add(deg);
                    out.push((anchor, deg));
                },
            )?;
            debug_assert!(matches!(outcome, AnchorBatchOutcome::Admitted));
            Ok(ControlFlow::Continue(()))
        })?;
        (out, bindings)
    };

    if !proven.is_still_valid(ctx.graph) {
        return Ok(false);
    }

    land_pairs_into_grouped_top_k(ctx, &all_pairs, total_bindings, top_k, sink)?;
    Ok(true)
}

/// Bounded top-k shortcut for `MorselAggDegreePlan::OneHop` on a `SingleNode`
/// grouped sink with `ORDER BY count(*) ASC|DESC [SKIP s] LIMIT l`.
/// Returns `Ok(true)` when answered directly into `sink` (with at most
/// `top_k.window` surviving nodes), or `Ok(false)` to fall back to the full
/// `MorselAggDegreePlan::OneHop` path.
pub(super) fn try_run_one_hop_degree_top_k(
    ctx: ExecCtx<'_>,
    anchor_target: &NodeTarget<'_>,
    proven: &ProvenHop,
    residual: &Residual<'_>,
    uniqueness: &KeyUniqueness,
    top_k: SingleOrderTopK,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    let require_non_null = match uniqueness {
        KeyUniqueness::None => {
            return try_run_one_hop_degree_top_k_unconstrained(
                ctx,
                anchor_target,
                proven,
                residual,
                top_k,
                sink,
            );
        }
        KeyUniqueness::IfNonNull(prop) => Some(prop),
        KeyUniqueness::Always => None,
    };
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let budget = parallel_budget::star_budget(n_anchors, 1);
    let per_worker = ScoredTopK::<NodeId>::window_bytes(top_k.window);
    let run_batch = |worker_ctx: ExecCtx<'_>,
                     batch: &[NodeId],
                     filter: &mut PreparedNodeFilter<'_>,
                     tallies: &WalkTallies,
                     acc: &mut DegreeTopKState|
     -> Result<ControlFlow<()>> {
        match for_each_admitted_anchor_degree(
            worker_ctx,
            batch,
            filter,
            proven,
            tallies,
            require_non_null,
            |anchor, deg| {
                acc.bindings = acc.bindings.saturating_add(deg);
                acc.top.offer(deg, anchor);
            },
        )? {
            AnchorBatchOutcome::Admitted => Ok(ControlFlow::Continue(())),
            AnchorBatchOutcome::Vetoed => {
                acc.declined = true;
                Ok(ControlFlow::Break(()))
            }
        }
    };

    let combined = if let Some(merged) = parallel::run_stream_parallel(
        ctx,
        &stream,
        budget,
        per_worker,
        DegreeTopKState::new(top_k),
        |worker_ctx, source| {
            let mut filter = PreparedNodeFilter::prepare(worker_ctx, anchor_target)?;
            let tallies = WalkTallies::default();
            let mut acc = DegreeTopKState::new(top_k);
            source.for_each_batch(worker_ctx.graph, |batch| {
                run_batch(worker_ctx, batch, &mut filter, &tallies, &mut acc)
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
        let mut acc = DegreeTopKState::new(top_k);
        stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
            run_batch(ctx, batch, &mut filter, &tallies, &mut acc)
        })?;
        acc
    };

    if combined.declined || !proven.is_still_valid(ctx.graph) {
        return Ok(false);
    }
    finish_top_k_into_sink(sink, combined.top, combined.bindings)?;
    Ok(true)
}
