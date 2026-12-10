//! Bounded top-k degree-scan shortcuts for `OneHop` `SingleNode` pure-count
//! queries (`ORDER BY count(*) ASC|DESC [SKIP s] LIMIT l`).

use std::ops::ControlFlow;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result, Value};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::group_key::GroupKey;
use crate::overlay::SeatShape;

use super::agg_fold::SingleOrderTopK;
use super::degree_count::{DegreeAggTarget, ProvenHop};
use super::kernels::program::NodeTarget;
use super::kernels::scan_stream;
use super::morsel_agg::{sync_group_charge, AggregateSink};
use super::morsel_agg_single_node::KeyUniqueness;
use super::morsel_agg_types::KeySpec;
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;
use super::pushdown::Residual;
use super::top_k::ScoredTopK;
use super::WalkTallies;

/// Filter one morsel of 1-hop anchors through `filter`, optionally verify an
/// invariant on `(batch, &mask)`, and invoke `on_degree(anchor, deg)` for every
/// surviving anchor with `deg > 0` under a single `AdjReadGuards` acquisition.
pub(super) fn for_each_admitted_anchor_degree(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
    proven: &ProvenHop,
    tallies: &WalkTallies,
    mut pre_check: impl FnMut(&[NodeId], &SelectionMask) -> ControlFlow<()>,
    mut on_degree: impl FnMut(NodeId, u64),
) -> Result<ControlFlow<()>> {
    ctx.graph.cancel_tick()?;
    let mut mask = SelectionMask::all_set(batch.len());
    filter.filter_batch(ctx, batch, &mut mask)?;
    if mask.count_ones(batch.len()) == 0 {
        return Ok(ControlFlow::Continue(()));
    }
    if pre_check(batch, &mask).is_break() {
        return Ok(ControlFlow::Break(()));
    }
    let guards = ctx.graph.base().adj_read_guards();
    for idx in mask.iter_set(batch.len()) {
        let anchor = batch[idx];
        let deg = proven.degree_with_guards(&guards, anchor, tallies);
        if deg > 0 {
            on_degree(anchor, deg);
        }
    }
    Ok(ControlFlow::Continue(()))
}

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
        if other.declined {
            self.declined = true;
            return;
        }
        self.bindings = self.bindings.saturating_add(other.bindings);
        if !self.declined {
            self.top.merge_from(other.top);
        }
    }
}

/// Inline group key avoiding per-group `Vec<GroupKey>` heap allocations for
/// 1- and 2-column `SingleNode` property groupings.
#[derive(PartialEq, Eq, Hash)]
enum CompactGroupKey {
    One(GroupKey),
    Two(GroupKey, GroupKey),
    Many(Vec<GroupKey>),
}

impl CompactGroupKey {
    fn from_extracted(mut keys: Vec<GroupKey>) -> Self {
        match keys.len() {
            1 => Self::One(keys.pop().expect("len == 1")),
            2 => {
                let k1 = keys.pop().expect("len == 2");
                let k0 = keys.pop().expect("len == 2");
                Self::Two(k0, k1)
            }
            _ => Self::Many(keys),
        }
    }

    fn as_charge_slice(&self) -> &[GroupKey] {
        match self {
            Self::One(k0) => std::slice::from_ref(k0),
            Self::Two(k0, _) => std::slice::from_ref(k0),
            Self::Many(ks) => ks.as_slice(),
        }
    }
}

/// Unconstrained `OneHop` top-k shortcut: collects `(NodeId, deg)` in parallel
/// without allocating per-node `Vec<AggAccum>` hash buckets, merges by
/// [`CompactGroupKey`] into a charged ordered [`IndexMap`] storing
/// `(rep_node, total_deg)` (zero `Vec<Value>` / `Vec<AggAccum>` / `Row`
/// allocations for non-winning groups), and selects only the top-`window`
/// groups into `sink`.
fn try_run_one_hop_degree_top_k_unconstrained(
    ctx: ExecCtx<'_>,
    anchor_target: &NodeTarget<'_>,
    proven: &ProvenHop,
    residual: &Residual<'_>,
    top_k: SingleOrderTopK,
    sink: &mut AggregateSink<'_>,
) -> Result<bool> {
    if !sink
        .key_specs
        .iter()
        .all(|k| matches!(k, KeySpec::NodeProp(_, _)))
    {
        return Ok(false);
    }
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let pairs_bytes = crate::workspace::buffer_bytes_saturating(
        n_anchors,
        std::mem::size_of::<(NodeId, u64)>() as u64,
    );
    let prop_buf_bytes = crate::workspace::value_buffer_bytes(BATCH_ROWS)
        .saturating_mul(sink.key_specs.len() as u64);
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
                for_each_admitted_anchor_degree(
                    worker_ctx,
                    batch,
                    &mut filter,
                    proven,
                    &tallies,
                    |_, _| ControlFlow::Continue(()),
                    |anchor, deg| {
                        bindings = bindings.saturating_add(deg);
                        out.push((anchor, deg));
                    },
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
            for_each_admitted_anchor_degree(
                ctx,
                batch,
                &mut filter,
                proven,
                &tallies,
                |_, _| ControlFlow::Continue(()),
                |anchor, deg| {
                    bindings = bindings.saturating_add(deg);
                    out.push((anchor, deg));
                },
            )
        })?;
        (out, bindings)
    };

    if !proven.is_still_valid(ctx.graph) {
        return Ok(false);
    }

    let k_len = sink.key_specs.len();
    let mut prop_bufs: Vec<Vec<Option<Value>>> =
        (0..k_len).map(|_| vec![None; BATCH_ROWS]).collect();
    let mut id_buf = Vec::with_capacity(BATCH_ROWS);
    let mut groups: IndexMap<CompactGroupKey, (NodeId, u64)> =
        IndexMap::with_capacity(all_pairs.len());
    let mut retained = ctx.graph.retain_bytes(0)?;
    let mut group_charge = WorkspaceCharge::retain_with(|| retained.total())?;
    let seat = SeatShape::of::<(NodeId, u64)>(1);
    let mut since_sync = 0usize;

    for chunk in all_pairs.chunks(BATCH_ROWS) {
        ctx.graph.cancel_tick()?;
        id_buf.clear();
        id_buf.extend(chunk.iter().map(|&(id, _)| id));
        for (k_idx, spec) in sink.key_specs.iter().enumerate() {
            if let KeySpec::NodeProp(_, prop) = spec {
                ctx.graph
                    .node_prop_batch(&id_buf, prop, &mut prop_bufs[k_idx][..chunk.len()]);
            }
        }
        for (i, &(node_id, deg)) in chunk.iter().enumerate() {
            let mut extracted = Vec::with_capacity(k_len);
            for buf in &mut prop_bufs {
                let v = buf[i].take().unwrap_or(Value::Null);
                extracted.push(GroupKey::new(&v));
            }
            let key = CompactGroupKey::from_extracted(extracted);
            let map_slots = groups.len();
            match groups.entry(key) {
                Entry::Occupied(mut entry) => {
                    entry.get_mut().1 = entry.get().1.saturating_add(deg);
                }
                Entry::Vacant(entry) => {
                    retained.add_group_landing(
                        ctx.graph,
                        map_slots,
                        entry.key().as_charge_slice(),
                        0,
                        seat,
                    )?;
                    entry.insert((node_id, deg));
                    since_sync += 1;
                    if since_sync >= BATCH_ROWS {
                        since_sync = 0;
                        sync_group_charge(&retained, &mut group_charge)?;
                    }
                }
            }
        }
    }
    sync_group_charge(&retained, &mut group_charge)?;

    let mut top = ScoredTopK::new(top_k.window, top_k.order);
    for (_, (rep_node, total_deg)) in groups {
        top.offer(total_deg, rep_node);
    }
    drop(group_charge);
    for (deg, node) in top.into_sorted_entries() {
        sink.record_node_count(node, u128::from(deg))?;
    }
    sink.bindings = total_bindings;
    sink.mark_single_node_unique();
    Ok(true)
}

/// Bounded top-k shortcut for `MorselAggDegreePlan::OneHop` with
/// `ORDER BY count(*) ASC|DESC [SKIP s] LIMIT l`.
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
    if matches!(uniqueness, KeyUniqueness::None) {
        return try_run_one_hop_degree_top_k_unconstrained(
            ctx,
            anchor_target,
            proven,
            residual,
            top_k,
            sink,
        );
    }
    let stream = scan_stream(ctx, anchor_target, residual)?;
    if stream.is_empty() {
        return Ok(proven.is_still_valid(ctx.graph));
    }
    let n_anchors = parallel_budget::stream_estimated_len(&stream, ctx.graph);
    let budget = parallel_budget::star_budget(n_anchors, 1);
    let per_worker = crate::workspace::buffer_bytes_saturating(
        top_k.window.get().saturating_add(1),
        std::mem::size_of::<(u64, NodeId)>() as u64,
    );
    let run_batch = |worker_ctx: ExecCtx<'_>,
                     batch: &[NodeId],
                     filter: &mut PreparedNodeFilter<'_>,
                     tallies: &WalkTallies,
                     acc: &mut DegreeTopKState| {
        for_each_admitted_anchor_degree(
            worker_ctx,
            batch,
            filter,
            proven,
            tallies,
            |b, mask| {
                if let KeyUniqueness::IfNonNull(prop) = uniqueness {
                    if !worker_ctx.graph.all_masked_prop_non_null(b, mask, prop) {
                        acc.declined = true;
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            },
            |anchor, deg| {
                acc.bindings = acc.bindings.saturating_add(deg);
                acc.top.offer(deg, anchor);
            },
        )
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
    for (deg, node) in combined.top.into_sorted_entries() {
        sink.record_node_count(node, u128::from(deg))?;
    }
    sink.bindings = combined.bindings;
    sink.mark_single_node_unique();
    Ok(true)
}
