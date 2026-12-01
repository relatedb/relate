//! Per-query lazy sorted CSR cache, multi-way galloping intersection, and exact
//! parallel-edge multiplicity accounting for WCOJ `Intersect` (ADR-0749).

use std::mem::size_of;
use std::ops::ControlFlow;

use relate_core::{NodeId, RelId, Result};
use relate_ir::{Direction, MatchMode};

use crate::graph::PeerHop;
use crate::hash_seed::IdMap;
use crate::overlay::{ExecGraph, RetainedTotal};
use crate::store::RelTypes;

/// Soft entry cap on the per-query lazy sorted CSR cache (~4 MiB of `PeerHop`).
/// Entries beyond this cap load into a bounded per-level scratch buffer so peak
/// memory stays bounded (ADR-0463, ADR-0555).
const MAX_CSR_CACHE_ENTRIES: usize = 262_144;

/// Direction tag for CSR cache keying.
#[inline]
fn dir_key(dir: Direction) -> u8 {
    match dir {
        Direction::Outgoing => 0,
        Direction::Incoming => 1,
        Direction::Both => 2,
    }
}

/// Handle to a sorted adjacency slice: either stored in [`CsrCache`] or held in
/// the caller's per-level overflow buffer when the cache cap is reached.
pub(super) enum SliceRef {
    Cached(usize),
    Local(usize),
}

/// Per-query lazy sorted CSR cache storing `(peer, rid)` sorted slices.
///
/// Keyed by `(node, dir_tag, type_slot)` where `type_slot` deduplicates
/// identical resolved relationship type filters across the pattern's edges.
pub(super) struct CsrCache {
    index: IdMap<(NodeId, u8, u16), usize>,
    entries: Vec<Vec<PeerHop>>,
    cached_entries: usize,
    charge: RetainedTotal,
    pub(super) store_reads: u64,
}

impl CsrCache {
    pub(super) fn new(graph: &ExecGraph<'_>) -> Result<Self> {
        Ok(Self {
            index: IdMap::default(),
            entries: Vec::new(),
            cached_entries: 0,
            charge: graph.retain_bytes(0)?,
            store_reads: 0,
        })
    }

    /// Ensure `(node, dir, type_slot)` is loaded and sorted. Returns `Cached(idx)`
    /// when served from or inserted into the cache, or `Local(idx)` in `overflow`
    /// when the cache cap is reached.
    pub(super) fn load(
        &mut self,
        graph: &ExecGraph<'_>,
        node: NodeId,
        dir: Direction,
        type_slot: u16,
        types: &RelTypes,
        overflow: &mut Vec<Vec<PeerHop>>,
    ) -> Result<SliceRef> {
        let key = (node, dir_key(dir), type_slot);
        if let Some(&idx) = self.index.get(&key) {
            return Ok(SliceRef::Cached(idx));
        }

        let mut list = Vec::new();
        graph.try_for_each_hop_resolved(node, dir, types, |rid, peer| {
            list.push(PeerHop { peer, rid });
            Ok::<(), relate_core::Error>(())
        })?;
        self.store_reads += list.len() as u64;
        list.sort_unstable_by_key(|h| (h.peer, h.rid));

        if self.cached_entries < MAX_CSR_CACHE_ENTRIES {
            let bytes = list.capacity().saturating_mul(size_of::<PeerHop>()) as u64
                + crate::workspace::map_entries_bytes(1);
            self.charge.add_bytes(graph, bytes)?;
            self.cached_entries = self.cached_entries.saturating_add(list.len());
            let idx = self.entries.len();
            self.entries.push(list);
            self.index.insert(key, idx);
            Ok(SliceRef::Cached(idx))
        } else {
            let idx = overflow.len();
            overflow.push(list);
            Ok(SliceRef::Local(idx))
        }
    }

    #[inline]
    pub(super) fn resolve<'a>(
        &'a self,
        r: &SliceRef,
        overflow: &'a [Vec<PeerHop>],
    ) -> &'a [PeerHop] {
        match *r {
            SliceRef::Cached(idx) => &self.entries[idx],
            SliceRef::Local(idx) => &overflow[idx],
        }
    }
}

/// Exponential (galloping) lower bound for `target` in `slice[start..]`,
/// which must be sorted ascending by `PeerHop::peer`.
#[inline]
pub(super) fn gallop_lower_bound(slice: &[PeerHop], start: usize, target: NodeId) -> usize {
    let len = slice.len();
    if start >= len || slice[start].peer >= target {
        return start;
    }
    let mut step = 1usize;
    let mut lo = start;
    while lo + step < len && slice[lo + step].peer < target {
        lo += step;
        step <<= 1;
    }
    let hi = (lo + step + 1).min(len);
    lo + 1 + slice[lo + 1..hi].partition_point(|h| h.peer < target)
}

/// Return the contiguous slice of `PeerHop` entries with `peer == target`,
/// or an empty slice if absent.
#[inline]
pub(super) fn peer_run(slice: &[PeerHop], target: NodeId) -> &[PeerHop] {
    let start = gallop_lower_bound(slice, 0, target);
    let mut end = start;
    while end < slice.len() && slice[end].peer == target {
        end += 1;
    }
    &slice[start..end]
}

/// Multi-way galloping intersection of `k >= 2` sorted `&[PeerHop]` slices.
///
/// Iterates distinct `peer` runs of the smallest slice and gallops into the
/// remaining `k - 1` slices, invoking `on_match(peer, runs)` with `runs`
/// ordered by the caller's original slice indices `0..k`.
pub(super) fn intersect_k_slices(
    slices: &[&[PeerHop]],
    mut on_match: impl FnMut(NodeId, &[&[PeerHop]]) -> Result<ControlFlow<()>>,
) -> Result<ControlFlow<()>> {
    let k = slices.len();
    debug_assert!(k >= 2);

    let mut order: Vec<usize> = (0..k).collect();
    order.sort_unstable_by_key(|&i| slices[i].len());

    let s0 = slices[order[0]];
    if s0.is_empty() {
        return Ok(ControlFlow::Continue(()));
    }

    let mut pos = vec![0usize; k];
    let mut runs: Vec<&[PeerHop]> = vec![&[]; k];

    while pos[0] < s0.len() {
        let cand = s0[pos[0]].peer;
        let mut end0 = pos[0] + 1;
        while end0 < s0.len() && s0[end0].peer == cand {
            end0 += 1;
        }
        runs[order[0]] = &s0[pos[0]..end0];
        pos[0] = end0;

        let mut matched = true;
        let mut exhausted = false;
        for oi in 1..k {
            let si = slices[order[oi]];
            let p = gallop_lower_bound(si, pos[oi], cand);
            pos[oi] = p;
            if p >= si.len() {
                matched = false;
                exhausted = true;
                break;
            }
            if si[p].peer != cand {
                matched = false;
                break;
            }
            let mut end_i = p + 1;
            while end_i < si.len() && si[end_i].peer == cand {
                end_i += 1;
            }
            runs[order[oi]] = &si[p..end_i];
            pos[oi] = end_i;
        }

        if matched && on_match(cand, &runs)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        if exhausted {
            break;
        }
    }

    Ok(ControlFlow::Continue(()))
}

/// Compute exact valid relationship tuple multiplicity across `runs`,
/// respecting `DifferentRelationships` vs `RepeatableElements` and `used_rels`.
pub(super) fn count_valid_rel_tuples(
    runs: &[&[PeerHop]],
    used_rels: &[RelId],
    mode: MatchMode,
) -> u128 {
    if mode == MatchMode::RepeatableElements {
        return runs
            .iter()
            .fold(1u128, |acc, r| acc.saturating_mul(r.len() as u128));
    }

    match runs {
        [] => 1,
        [r0] => r0.iter().filter(|h| !used_rels.contains(&h.rid)).count() as u128,
        [r0, r1] => {
            let c0 = r0.iter().filter(|h| !used_rels.contains(&h.rid)).count() as u128;
            if c0 == 0 {
                return 0;
            }
            let c1 = r1.iter().filter(|h| !used_rels.contains(&h.rid)).count() as u128;
            if c1 == 0 {
                return 0;
            }
            let overlap = r0
                .iter()
                .filter(|h| {
                    !used_rels.contains(&h.rid)
                        && r1.binary_search_by_key(&h.rid, |x| x.rid).is_ok()
                })
                .count() as u128;
            c0.saturating_mul(c1).saturating_sub(overlap)
        }
        _ => {
            let mut picked = Vec::with_capacity(runs.len());
            count_distinct_rec(runs, 0, used_rels, &mut picked)
        }
    }
}

fn count_distinct_rec(
    runs: &[&[PeerHop]],
    idx: usize,
    used_rels: &[RelId],
    picked: &mut Vec<RelId>,
) -> u128 {
    if idx == runs.len() {
        return 1;
    }
    let mut total = 0u128;
    for h in runs[idx] {
        if used_rels.contains(&h.rid) || picked.contains(&h.rid) {
            continue;
        }
        picked.push(h.rid);
        total = total.saturating_add(count_distinct_rec(runs, idx + 1, used_rels, picked));
        picked.pop();
    }
    total
}
