//! Morsel-batch cross-slot predicate evaluation (`a <> b`, `a = b`,
//! `[NOT] (a)-[:T]-(b)`, `[NOT] EXISTS { (a)-[:T]-(b) }`) inside
//! `MorselPipeline`.
//!
//! Each compiled [`CrossSlotFilter`] attaches to the earliest pipeline stage
//! where both referenced node slots are bound (`max_slot == 0` at the start
//! stage; `max_slot == j + 1` at hop `j`), with integer node comparisons sorted
//! ahead of CSR edge-existence probes so cheap comparisons clear
//! [`SelectionMask`] bits before any adjacency lookup.

use relate_core::{NodeId, Result};
use relate_ir::Direction;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::SelectionMask;
use crate::exec::join::csr_intersect::{peer_run, CsrCache};
use crate::exec::kernels::matcher::{CrossSlotFilter, NodeSlotCmpOp};
use crate::exec::kernels::program::InternedLabels;
use crate::exec::morsel_pipeline::MorselChunk;
use crate::graph::MorselReadGuards;
use crate::overlay::ExecGraph;
use crate::store::RelTypes;
use crate::UsedSet;

/// One cross-slot filter prepared with resolved labels, relationship types,
/// and a deduplicated [`CsrCache`] type slot.
pub(crate) enum PreparedCrossFilter<'a> {
    NodeSlotCmp {
        slot_a: usize,
        slot_b: usize,
        op: NodeSlotCmpOp,
    },
    EdgeExists {
        slot_a: usize,
        slot_b: usize,
        dir: Direction,
        type_slot: u16,
        types: RelTypes,
        labels_a: InternedLabels<'a>,
        labels_b: InternedLabels<'a>,
        negated: bool,
    },
}

impl PreparedCrossFilter<'_> {
    #[inline]
    fn is_node_cmp(&self) -> bool {
        matches!(self, Self::NodeSlotCmp { .. })
    }
}

/// Cross-slot filters partitioned by pipeline stage, plus a [`CsrCache`]
/// for `EdgeExists` probes (empty when unused).
pub(crate) struct StageCrossFilters<'a> {
    start: Vec<PreparedCrossFilter<'a>>,
    hops: Vec<Vec<PreparedCrossFilter<'a>>>,
    csr_cache: CsrCache,
    seen_scratch: UsedSet,
}

impl<'a> StageCrossFilters<'a> {
    /// Prepare all `filters` for a `k`-hop pipeline window whose node slots are
    /// shifted down by `slot_offset` relative to the original chain.
    pub(crate) fn prepare(
        ctx: ExecCtx<'_>,
        filters: &[CrossSlotFilter<'a>],
        k: usize,
        slot_offset: usize,
    ) -> Result<Self> {
        let mut start = Vec::new();
        let mut hops: Vec<Vec<PreparedCrossFilter<'a>>> = (0..k).map(|_| Vec::new()).collect();
        let mut unique_types: Vec<RelTypes> = Vec::new();

        let shift = |slot: usize| {
            slot.checked_sub(slot_offset).ok_or_else(|| {
                relate_core::Error::semantic("cross-slot filter slot precedes pipeline window")
            })
        };
        for &raw in filters {
            let [raw_a, raw_b] = raw.slots();
            let slot_a = shift(raw_a)?;
            let slot_b = shift(raw_b)?;
            let max_slot = slot_a.max(slot_b);
            debug_assert!(
                max_slot <= k,
                "cross-slot filter max_slot {max_slot} exceeds pipeline hop count {k}"
            );

            let prepared = match raw {
                CrossSlotFilter::NodeSlotCmp { op, .. } => {
                    PreparedCrossFilter::NodeSlotCmp { slot_a, slot_b, op }
                }
                CrossSlotFilter::EdgeExists {
                    rel,
                    dir,
                    node_a,
                    node_b,
                    negated,
                    ..
                } => {
                    let types = ctx.graph.rel_types_of(rel);
                    let pos = unique_types
                        .iter()
                        .position(|t| t == &types)
                        .unwrap_or_else(|| {
                            let pos = unique_types.len();
                            unique_types.push(types.clone());
                            pos
                        });
                    let type_slot = u16::try_from(pos).map_err(|_| {
                        relate_core::Error::semantic("cross-slot filter type slots exceed u16")
                    })?;
                    PreparedCrossFilter::EdgeExists {
                        slot_a,
                        slot_b,
                        dir,
                        type_slot,
                        types,
                        labels_a: InternedLabels::resolve(ctx, node_a),
                        labels_b: InternedLabels::resolve(ctx, node_b),
                        negated,
                    }
                }
            };

            if max_slot == 0 {
                start.push(prepared);
            } else {
                hops[max_slot - 1].push(prepared);
            }
        }

        // Run cheap NodeSlotCmp filters before CSR EdgeExists probes at every stage.
        start.sort_by_key(|f| !f.is_node_cmp());
        for stage in &mut hops {
            stage.sort_by_key(|f| !f.is_node_cmp());
        }

        Ok(Self {
            start,
            hops,
            csr_cache: CsrCache::new(ctx.graph)?,
            seen_scratch: UsedSet::default(),
        })
    }

    #[inline]
    pub(crate) fn has_start_filters(&self) -> bool {
        !self.start.is_empty()
    }

    /// Evaluate start-stage (`max_slot == 0`) cross-slot filters on `chunk`.
    pub(crate) fn eval_start(
        &mut self,
        ctx: ExecCtx<'_>,
        chunk: &MorselChunk,
        mask: &mut SelectionMask,
    ) -> Result<()> {
        eval_filters(
            ctx,
            &self.start,
            &mut self.csr_cache,
            &mut self.seen_scratch,
            chunk,
            mask,
        )
    }

    /// Evaluate hop `j` (`max_slot == j + 1`) cross-slot filters on `chunk`.
    pub(crate) fn eval_hop(
        &mut self,
        ctx: ExecCtx<'_>,
        j: usize,
        chunk: &MorselChunk,
        mask: &mut SelectionMask,
    ) -> Result<()> {
        eval_filters(
            ctx,
            &self.hops[j],
            &mut self.csr_cache,
            &mut self.seen_scratch,
            chunk,
            mask,
        )
    }
}

/// Pure anchor-side selection from precomputed endpoint degrees `(deg_a, deg_b)`.
#[inline]
fn pick_smaller_side(
    deg_a: usize,
    deg_b: usize,
    a: NodeId,
    dir: Direction,
    b: NodeId,
) -> (NodeId, Direction, NodeId, usize, bool) {
    if deg_b < deg_a {
        (b, dir.flip(), a, deg_b, true)
    } else {
        (a, dir, b, deg_a, false)
    }
}

/// Read path for `EdgeExists` probes: either per-morsel read guards (clean
/// read-only snapshot) or the overlay-aware `ExecGraph` fallback.
enum EdgeProbeAccess<'a> {
    Guarded(&'a MorselReadGuards<'a>, u64),
    Overlay,
}

impl EdgeProbeAccess<'_> {
    #[inline]
    fn admits_node(
        &self,
        graph: &ExecGraph<'_>,
        labels: &InternedLabels<'_>,
        node: NodeId,
    ) -> bool {
        match self {
            Self::Guarded(g, ts) => labels.admits_with_guard(&g.nodes, *ts, node),
            Self::Overlay => labels.admits(graph, node),
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn load_slice(
        &self,
        graph: &ExecGraph<'_>,
        csr_cache: &mut CsrCache,
        seen_scratch: &mut UsedSet,
        anchor: NodeId,
        scan_dir: Direction,
        type_slot: u16,
        types: &RelTypes,
    ) -> Result<crate::exec::join::csr_intersect::LoadedSlice> {
        match self {
            Self::Guarded(g, _) => csr_cache.load_with_guards(
                graph,
                &g.adj,
                &g.rels,
                anchor,
                scan_dir,
                type_slot,
                types,
                seen_scratch,
            ),
            Self::Overlay => csr_cache.load(graph, anchor, scan_dir, type_slot, types),
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn edge_exists(
        &self,
        graph: &ExecGraph<'_>,
        csr_cache: &mut CsrCache,
        seen_scratch: &mut UsedSet,
        a: NodeId,
        b: NodeId,
        dir: Direction,
        type_slot: u16,
        types: &RelTypes,
        labels_a: &InternedLabels<'_>,
        labels_b: &InternedLabels<'_>,
    ) -> Result<bool> {
        if !self.admits_node(graph, labels_a, a) || !self.admits_node(graph, labels_b, b) {
            return Ok(false);
        }
        // Probe an already-cached sorted CSR slice in O(log deg) before
        // paying to load and sort an uncached neighbor list on the other side.
        if let Some(slice) = csr_cache.get_cached(a, dir, type_slot) {
            return Ok(!peer_run(slice.as_slice(), b).is_empty());
        }
        if let Some(slice) = csr_cache.get_cached(b, dir.flip(), type_slot) {
            return Ok(!peer_run(slice.as_slice(), a).is_empty());
        }
        match self {
            Self::Guarded(g, _) => {
                let deg_a = g.adj.typed_adj_len(a, dir, types);
                let deg_b = g.adj.typed_adj_len(b, dir.flip(), types);
                let (anchor, scan_dir, target, min_deg, _) =
                    pick_smaller_side(deg_a, deg_b, a, dir, b);
                if min_deg == 0 {
                    return Ok(false);
                }
                let slice = self.load_slice(
                    graph,
                    csr_cache,
                    seen_scratch,
                    anchor,
                    scan_dir,
                    type_slot,
                    types,
                )?;
                Ok(!peer_run(slice.as_slice(), target).is_empty())
            }
            Self::Overlay => {
                let deg_a = graph.typed_adj_len_resolved(a, dir, types);
                let deg_b = graph.typed_adj_len_resolved(b, dir.flip(), types);
                let (anchor, scan_dir, target, _, _) = pick_smaller_side(deg_a, deg_b, a, dir, b);
                let slice = self.load_slice(
                    graph,
                    csr_cache,
                    seen_scratch,
                    anchor,
                    scan_dir,
                    type_slot,
                    types,
                )?;
                Ok(!peer_run(slice.as_slice(), target).is_empty())
            }
        }
    }
}

/// If at least 4 active rows in `mask` all share a single constant `NodeId`
/// in `col`, return that constant node so its sorted CSR slice can be loaded
/// once and binary-searched across the whole chunk (REL8-317).
fn constant_active_node(col: &[NodeId], mask: &SelectionMask) -> Option<NodeId> {
    let mut first: Option<NodeId> = None;
    let mut count = 0usize;
    for i in mask.iter_set(col.len()) {
        let id = col[i];
        match first {
            None => first = Some(id),
            Some(prev) if prev != id => return None,
            Some(_) => {}
        }
        count += 1;
    }
    (count >= 4).then_some(first).flatten()
}

#[allow(clippy::too_many_arguments)]
fn eval_constant_anchor_exists(
    graph: &ExecGraph<'_>,
    access: &EdgeProbeAccess<'_>,
    csr_cache: &mut CsrCache,
    seen_scratch: &mut UsedSet,
    anchor: NodeId,
    targets: &[NodeId],
    scan_dir: Direction,
    type_slot: u16,
    types: &RelTypes,
    anchor_labels: &InternedLabels<'_>,
    target_labels: &InternedLabels<'_>,
    negated: bool,
    mask: &mut SelectionMask,
) -> Result<()> {
    if !access.admits_node(graph, anchor_labels, anchor) {
        if !negated {
            *mask = SelectionMask::all_set(0);
        }
        return Ok(());
    }
    let slice = access.load_slice(
        graph,
        csr_cache,
        seen_scratch,
        anchor,
        scan_dir,
        type_slot,
        types,
    )?;
    if slice.is_empty() {
        if !negated {
            *mask = SelectionMask::all_set(0);
        }
        return Ok(());
    }
    let hops = slice.as_slice();
    for (i, &target) in targets.iter().enumerate() {
        if !mask.is_set(i) {
            continue;
        }
        graph.cancel_tick()?;
        let found =
            access.admits_node(graph, target_labels, target) && !peer_run(hops, target).is_empty();
        if found == negated {
            mask.clear(i);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_edge_exists(
    graph: &ExecGraph<'_>,
    access: &EdgeProbeAccess<'_>,
    csr_cache: &mut CsrCache,
    seen_scratch: &mut UsedSet,
    col_a: &[NodeId],
    col_b: &[NodeId],
    dir: Direction,
    type_slot: u16,
    types: &RelTypes,
    labels_a: &InternedLabels<'_>,
    labels_b: &InternedLabels<'_>,
    negated: bool,
    mask: &mut SelectionMask,
) -> Result<()> {
    if let Some(a0) = constant_active_node(col_a, mask) {
        return eval_constant_anchor_exists(
            graph,
            access,
            csr_cache,
            seen_scratch,
            a0,
            col_b,
            dir,
            type_slot,
            types,
            labels_a,
            labels_b,
            negated,
            mask,
        );
    }
    if let Some(b0) = constant_active_node(col_b, mask) {
        return eval_constant_anchor_exists(
            graph,
            access,
            csr_cache,
            seen_scratch,
            b0,
            col_a,
            dir.flip(),
            type_slot,
            types,
            labels_b,
            labels_a,
            negated,
            mask,
        );
    }
    for i in 0..col_a.len() {
        if !mask.is_set(i) {
            continue;
        }
        graph.cancel_tick()?;
        let found = access.edge_exists(
            graph,
            csr_cache,
            seen_scratch,
            col_a[i],
            col_b[i],
            dir,
            type_slot,
            types,
            labels_a,
            labels_b,
        )?;
        if found == negated {
            mask.clear(i);
        }
    }
    Ok(())
}

fn eval_filters(
    ctx: ExecCtx<'_>,
    filters: &[PreparedCrossFilter<'_>],
    csr_cache: &mut CsrCache,
    seen_scratch: &mut UsedSet,
    chunk: &MorselChunk,
    mask: &mut SelectionMask,
) -> Result<()> {
    if filters.is_empty() {
        return Ok(());
    }
    let count = chunk.len();
    let graph = ctx.graph;
    let batched_read = graph.has_no_pending_writes();
    // Acquire read guards lazily once per `eval_filters` call in canonical lock
    // order (`out_delta -> out_sealed -> in_delta -> in_sealed -> rels -> nodes`)
    // only if an `EdgeExists` filter actually has surviving rows; dropped before
    // returning so writers and downstream stages are never blocked.
    let mut guards: Option<MorselReadGuards<'_>> = None;

    for filter in filters {
        if mask.count_ones(count) == 0 {
            break;
        }
        match filter {
            PreparedCrossFilter::NodeSlotCmp { slot_a, slot_b, op } => {
                let col_a = &chunk.nodes[*slot_a];
                let col_b = &chunk.nodes[*slot_b];
                for i in 0..count {
                    if mask.is_set(i) && !op.matches(col_a[i], col_b[i]) {
                        mask.clear(i);
                    }
                }
            }
            PreparedCrossFilter::EdgeExists {
                slot_a,
                slot_b,
                dir,
                type_slot,
                types,
                labels_a,
                labels_b,
                negated,
            } => {
                let access = if batched_read {
                    let g = guards.get_or_insert_with(|| graph.base().morsel_read_guards());
                    EdgeProbeAccess::Guarded(g, graph.snapshot_ts())
                } else {
                    EdgeProbeAccess::Overlay
                };
                eval_edge_exists(
                    graph,
                    &access,
                    csr_cache,
                    seen_scratch,
                    &chunk.nodes[*slot_a][..count],
                    &chunk.nodes[*slot_b][..count],
                    *dir,
                    *type_slot,
                    types,
                    labels_a,
                    labels_b,
                    *negated,
                    mask,
                )?;
            }
        }
    }
    Ok(())
}
