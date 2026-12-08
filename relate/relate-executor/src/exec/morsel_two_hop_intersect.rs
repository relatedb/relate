//! Bidirectional 2-hop fixed-endpoint sorted CSR intersection (REL8-1531).
//!
//! When a 2-hop `PipelineRunner` pattern `(a)-[r0]->(m)-[r1]->(b)` has bounded
//! point-seeked endpoints on both ends (`a` from `starts`, `b` from an indexed
//! row-closed property map on `h1.pattern`), expanding left-to-right visits
//! `O(sum_{m in N(a)} deg(m))` edges. Intersecting the sorted CSR adjacency
//! slices of `a` (along `h0.traverse`) and `b` (along `h1.traverse.flip()`)
//! via the shared `intersect_k_slices` kernel answers the 2-hop join in
//! `O(deg(a) + deg(b))` time while preserving `DifferentRelationships`
//! (`r0 != r1`), parallel-edge multiplicity, midpoint/endpoint filters, and
//! stage cross-filters.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use relate_core::{NodeId, Result, Value};
use relate_ir::NodePattern;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::SelectionMask;
use crate::eval::eval;
use crate::exec::join::csr_intersect::{intersect_k_slices, CsrCache};
use crate::exec::morsel_cross_filter::StageCrossFilters;
use crate::exec::morsel_pipeline::{
    MorselChunk, MorselSink, PipelineRunner, PreparedHop, PreparedNodeFilter,
};
use crate::row::Row;

/// Maximum endpoint cardinality on either side for bidirectional 2-hop CSR
/// intersection. Above this threshold, standard batched expansion wins.
const MAX_INTERSECT_ENDPOINTS: usize = 8;

#[cfg(test)]
static TWO_HOP_INTERSECT_ENGAGEMENTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn take_two_hop_intersect_engagements() -> usize {
    TWO_HOP_INTERSECT_ENGAGEMENTS.swap(0, Ordering::Relaxed)
}

/// Filter a small slice of endpoint node IDs (`<= MAX_INTERSECT_ENDPOINTS`)
/// through a `PreparedNodeFilter`, returning the surviving IDs.
fn filter_small_ids(
    ctx: ExecCtx<'_>,
    ids: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
) -> Result<Vec<NodeId>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    ctx.graph.cancel_tick()?;
    let mut mask = SelectionMask::all_set(ids.len());
    filter.filter_batch(ctx, ids, &mut mask)?;
    let mut out = Vec::with_capacity(mask.count_ones(ids.len()));
    for (i, &id) in ids.iter().enumerate() {
        if mask.is_set(i) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Resolve an indexed, row-closed inline property map on `pattern` to at most
/// `MAX_INTERSECT_ENDPOINTS` node IDs. Returns `Ok(None)` when `pattern` has
/// no row-closed indexed property seek or exceeds the endpoint cap.
fn resolve_indexed_far_endpoints(
    ctx: ExecCtx<'_>,
    pattern: &NodePattern,
) -> Result<Option<Vec<NodeId>>> {
    let Some(props_expr) = pattern.properties.as_ref() else {
        return Ok(None);
    };
    if pattern.labels.is_empty()
        || !matches!(pattern.label_scan(), relate_ir::LabelScanShape::Conjunction)
    {
        return Ok(None);
    }
    let mut vars = HashSet::new();
    relate_ir::expr_vars(props_expr, &mut vars);
    if !vars.is_empty() {
        return Ok(None);
    }
    let empty = Row::new();
    let Value::Map(map) = eval(ctx.graph, &empty, props_expr, ctx.params)? else {
        return Ok(None);
    };
    if map.is_empty() {
        return Ok(None);
    }
    let labels: Vec<String> = pattern.labels.iter().map(|(l, _)| l.to_string()).collect();
    let has_index = labels.iter().any(|lbl| {
        map.keys()
            .any(|prop| ctx.graph.named_index_by_schema(lbl, prop).is_some())
    });
    if !has_index {
        return Ok(None);
    }
    let map_btree: BTreeMap<String, Value> =
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let Some(ids) =
        ctx.graph
            .lookup_nodes_upto(&labels, &map_btree, Some(MAX_INTERSECT_ENDPOINTS + 1))
    else {
        return Ok(None);
    };
    if ids.len() > MAX_INTERSECT_ENDPOINTS {
        return Ok(None);
    }
    Ok(Some(ids))
}

/// Apply midpoint filter, hop-0 and hop-1 cross-filters, compact `chunk`, and
/// hand surviving rows to `sink`.
fn flush_chunk(
    ctx: ExecCtx<'_>,
    chunk: &mut MorselChunk,
    h0_filter: &mut PreparedNodeFilter<'_>,
    cross_filters: &mut StageCrossFilters<'_>,
    sink: &mut dyn MorselSink,
) -> Result<()> {
    let n = chunk.len();
    if n == 0 {
        return Ok(());
    }
    let mut mask = SelectionMask::all_set(n);
    h0_filter.filter_batch(ctx, &chunk.nodes[1][..n], &mut mask)?;
    if mask.count_ones(n) > 0 {
        cross_filters.eval_hop(ctx, 0, chunk, &mut mask)?;
    }
    if mask.count_ones(n) > 0 {
        cross_filters.eval_hop(ctx, 1, chunk, &mut mask)?;
    }
    let surviving = mask.count_ones(n);
    if surviving == 0 {
        chunk.clear();
        return Ok(());
    }
    if surviving < n {
        let num_nodes = chunk.nodes.len();
        let num_rels = chunk.rels.len();
        chunk.compact_with_mask(&mask, num_nodes, num_rels);
    }
    sink.consume(ctx, chunk)?;
    chunk.clear();
    Ok(())
}

impl<'a> PipelineRunner<'a> {
    pub(super) fn try_two_hop_intersect(
        &mut self,
        starts: &[NodeId],
        start_filter: &mut PreparedNodeFilter<'a>,
        sink: &mut dyn MorselSink,
    ) -> Result<bool> {
        let [h0, h1] = self.core.hops.as_mut_slice() else {
            return Ok(false);
        };
        try_two_hop_csr_intersect(
            self.ctx,
            starts,
            start_filter,
            h0,
            h1,
            &mut self.core.cross_filters,
            &mut self.stage_chunks[2],
            sink,
        )
    }
}

/// Attempt to answer a 2-hop `PipelineRunner` execution via bidirectional
/// sorted CSR intersection. Returns `Ok(true)` when the far endpoint resolved
/// via a bounded indexed point seek and the entire execution was answered;
/// `Ok(false)` when the caller should fall through to normal expansion.
#[allow(clippy::too_many_arguments)]
fn try_two_hop_csr_intersect(
    ctx: ExecCtx<'_>,
    starts: &[NodeId],
    start_filter: &mut PreparedNodeFilter<'_>,
    h0: &mut PreparedHop<'_>,
    h1: &mut PreparedHop<'_>,
    cross_filters: &mut StageCrossFilters<'_>,
    chunk: &mut MorselChunk,
    sink: &mut dyn MorselSink,
) -> Result<bool> {
    if starts.len() > MAX_INTERSECT_ENDPOINTS
        || h0.expand_into.is_some()
        || h1.expand_into.is_some()
        || cross_filters.has_start_filters()
    {
        return Ok(false);
    }
    let Some(raw_ends) = resolve_indexed_far_endpoints(ctx, h1.pattern)? else {
        return Ok(false);
    };

    #[cfg(test)]
    TWO_HOP_INTERSECT_ENGAGEMENTS.fetch_add(1, Ordering::Relaxed);

    let valid_starts = filter_small_ids(ctx, starts, start_filter)?;
    if valid_starts.is_empty() {
        return Ok(true);
    }
    let valid_ends = filter_small_ids(ctx, &raw_ends, &mut h1.filter)?;
    if valid_ends.is_empty() {
        return Ok(true);
    }

    let mut csr_cache = CsrCache::new(ctx.graph)?;
    chunk.clear();

    for &a in &valid_starts {
        if sink.halted() {
            break;
        }
        ctx.graph.cancel_tick()?;
        let sa = csr_cache.load(ctx.graph, a, h0.traverse, 0, &h0.types)?;
        if sa.is_empty() {
            continue;
        }
        for &b in &valid_ends {
            if sink.halted() {
                break;
            }
            ctx.graph.cancel_tick()?;
            let sb = csr_cache.load(ctx.graph, b, h1.traverse.flip(), 1, &h1.types)?;
            if sb.is_empty() {
                continue;
            }
            let _ = intersect_k_slices(&[sa.as_slice(), sb.as_slice()], |mid, runs| {
                for ha in runs[0] {
                    for hb in runs[1] {
                        // DifferentRelationships: edge uniqueness along the 2-hop path.
                        if ha.rid == hb.rid {
                            continue;
                        }
                        chunk.nodes[0].push(a);
                        chunk.nodes[1].push(mid);
                        chunk.nodes[2].push(b);
                        chunk.rels[0].push(ha.rid);
                        chunk.rels[1].push(hb.rid);
                        chunk.weights.push(1);
                        if chunk.is_full() {
                            flush_chunk(ctx, chunk, &mut h0.filter, cross_filters, sink)?;
                            if sink.halted() {
                                return Ok(ControlFlow::Break(()));
                            }
                        }
                    }
                }
                Ok(ControlFlow::Continue(()))
            })?;
        }
    }
    if !chunk.is_empty() && !sink.halted() {
        flush_chunk(ctx, chunk, &mut h0.filter, cross_filters, sink)?;
    }
    Ok(true)
}
