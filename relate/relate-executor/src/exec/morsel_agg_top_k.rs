//! Bounded top-k degree-scan shortcuts for `OneHop` `SingleNode` pure-count
//! queries (`ORDER BY count(*) DESC|ASC [SKIP s] LIMIT l`).

use std::ops::ControlFlow;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};

use super::degree_count::{DegreeAggTarget, ProvenHop};
use super::kernels::scan_stream;
use super::morsel_agg::AggregateSink;
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;
use super::pushdown::Residual;
use super::WalkTallies;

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
