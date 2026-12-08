//! Bidirectional 2-hop fixed-endpoint sorted CSR intersection inside
//! [`super::morsel_pipeline::PipelineRunner`] (`REL8-1531`, Pokec `q07`).
//!
//! When a 2-hop chain `(a)-[r1]-(m)-[r2]-(b)` has a small start set (`a`, e.g.
//! from an index seek or bound node) AND the far endpoint `b` resolves via an
//! exact point lookup (`point_candidates_capped`), intersecting the sorted CSR
//! adjacency slices `adj(a, dir1) ∩ adj(b, dir2.flip())` takes
//! `O(deg(a) + deg(b))` instead of expanding all 2-hop neighbors of `a` and
//! filtering `b` afterward.

use relate_core::{NodeId, Result};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::exec::join::csr_intersect::CsrCache;
use crate::exec::morsel_cross_filter::StageCrossFilters;
use crate::exec::morsel_pipeline::{MorselChunk, MorselSink, PreparedHop, PreparedNodeFilter};
use crate::graph::PeerHop;
use crate::pattern_walk::{point_candidates_capped, Capped};
use crate::row::Row;

/// Maximum endpoint cardinality on either side for bidirectional 2-hop CSR
/// intersection (keeps pair count bounded to `<= 256`).
const MAX_INTERSECT_ENDPOINTS: usize = 16;

fn filter_small_ids(
    ctx: ExecCtx<'_>,
    ids: &[NodeId],
    filter: &mut PreparedNodeFilter<'_>,
) -> Result<Vec<NodeId>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(ids.len());
    for batch in ids.chunks(BATCH_ROWS) {
        let mut mask = SelectionMask::all_set(batch.len());
        filter.filter_batch(ctx, batch, &mut mask)?;
        for idx in mask.iter_set(batch.len()) {
            out.push(batch[idx]);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn flush_chunk(
    ctx: ExecCtx<'_>,
    chunk: &mut MorselChunk,
    mid_filter: &mut PreparedNodeFilter<'_>,
    cross_filters: &mut StageCrossFilters<'_>,
    sink: &mut dyn MorselSink,
) -> Result<()> {
    let n = chunk.len();
    if n == 0 {
        return Ok(());
    }
    let mut mask = SelectionMask::all_set(n);
    mid_filter.filter_batch(ctx, &chunk.nodes[1][..n], &mut mask)?;
    if mask.count_ones(n) == 0 {
        chunk.clear();
        return Ok(());
    }
    cross_filters.eval_hop(ctx, 0, chunk, &mut mask)?;
    if mask.count_ones(n) == 0 {
        chunk.clear();
        return Ok(());
    }
    cross_filters.eval_hop(ctx, 1, chunk, &mut mask)?;
    let surviving = mask.count_ones(n);
    if surviving == 0 {
        chunk.clear();
        return Ok(());
    }
    if surviving < n {
        chunk.compact_with_mask(&mask, 3, 2);
    }
    sink.consume(ctx, chunk)?;
    chunk.clear();
    Ok(())
}

/// Emit all `(a, m, b, rid0, rid1)` pairs where `m` appears in both sorted
/// slices `sa` and `sb` with `rid0 != rid1` (`DifferentRelationships`),
/// flushing bounded `BATCH_ROWS` chunks to `sink`.
#[allow(clippy::too_many_arguments)]
fn intersect_pair(
    ctx: ExecCtx<'_>,
    a: NodeId,
    b: NodeId,
    sa: &[PeerHop],
    sb: &[PeerHop],
    chunk: &mut MorselChunk,
    mid_filter: &mut PreparedNodeFilter<'_>,
    cross_filters: &mut StageCrossFilters<'_>,
    sink: &mut dyn MorselSink,
) -> Result<()> {
    let mut ia = 0usize;
    let mut ib = 0usize;
    while ia < sa.len() && ib < sb.len() {
        if sink.halted() {
            return Ok(());
        }
        let pa = sa[ia].peer;
        let pb = sb[ib].peer;
        if pa < pb {
            // Gallop forward in `sa` to the first entry >= `pb`.
            let rem = &sa[ia..];
            ia += rem.partition_point(|h| h.peer < pb);
            continue;
        }
        if pb < pa {
            let rem = &sb[ib..];
            ib += rem.partition_point(|h| h.peer < pa);
            continue;
        }
        // Common middle node `m = pa == pb`: gather full parallel-edge runs.
        let m = pa;
        let mut ea = ia + 1;
        while ea < sa.len() && sa[ea].peer == m {
            ea += 1;
        }
        let mut eb = ib + 1;
        while eb < sb.len() && sb[eb].peer == m {
            eb += 1;
        }
        for ha in &sa[ia..ea] {
            for hb in &sb[ib..eb] {
                if ha.rid == hb.rid {
                    continue;
                }
                chunk.nodes[0].push(a);
                chunk.nodes[1].push(m);
                chunk.nodes[2].push(b);
                chunk.rels[0].push(ha.rid);
                chunk.rels[1].push(hb.rid);
                if chunk.len() >= BATCH_ROWS {
                    ctx.graph.cancel_tick()?;
                    flush_chunk(ctx, chunk, mid_filter, cross_filters, sink)?;
                    if sink.halted() {
                        return Ok(());
                    }
                }
            }
        }
        ia = ea;
        ib = eb;
    }
    Ok(())
}

/// Attempt to answer a 2-hop `PipelineRunner` execution via bidirectional
/// sorted CSR intersection. Returns `Ok(true)` when the far endpoint resolved
/// via a bounded point seek and the entire execution was answered; `Ok(false)`
/// when the caller should fall through to normal left-to-right expansion.
pub(super) fn try_two_hop_csr_intersect(
    ctx: ExecCtx<'_>,
    starts: &[NodeId],
    start_filter: &mut PreparedNodeFilter<'_>,
    hops: &mut [PreparedHop<'_>],
    cross_filters: &mut StageCrossFilters<'_>,
    chunk: &mut MorselChunk,
    sink: &mut dyn MorselSink,
) -> Result<bool> {
    let [h0, h1] = hops else {
        return Ok(false);
    };
    if starts.len() > MAX_INTERSECT_ENDPOINTS
        || h0.expand_into.is_some()
        || h1.expand_into.is_some()
        || cross_filters.has_start_filters()
    {
        return Ok(false);
    }
    let Some(Capped::Within(raw_ends)) = point_candidates_capped(
        ctx.graph,
        h1.pattern,
        &Row::new(),
        ctx.params,
        &[],
        MAX_INTERSECT_ENDPOINTS,
    )?
    else {
        return Ok(false);
    };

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
            intersect_pair(
                ctx,
                a,
                b,
                sa.as_slice(),
                sb.as_slice(),
                chunk,
                &mut h0.filter,
                cross_filters,
                sink,
            )?;
        }
    }

    if !sink.halted() {
        flush_chunk(ctx, chunk, &mut h0.filter, cross_filters, sink)?;
    }
    Ok(true)
}
