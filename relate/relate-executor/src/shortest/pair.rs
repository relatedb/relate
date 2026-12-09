//! The pair search: one shortest trail between two distinct nodes, by the
//! ADR-0037 shallow intersection or the ADR-0034 bidirectional BFS.

use std::collections::VecDeque;

use relate_core::{NodeId, RelId, Result};
use relate_ir::Direction;

use crate::graph::HopBuf;
use crate::hash_seed::IdMap;

use super::layered::{CountOutcome, ShortestCount};
use super::scratch::{BfsScratch, BidirBorrow, TreeView};
use super::{unique_rels, Search};

impl Search<'_, '_> {
    /// The pair answer as trails: every shortest trail for an all-path
    /// search (`all`), the one [`pair`] picks (or none) otherwise. Order
    /// unspecified for the all-path form. Same precondition as [`pair`].
    pub(crate) fn pair_trails(&self, start: NodeId, end: NodeId) -> Result<Vec<Vec<RelId>>> {
        if self.all {
            self.all_shortest_trails(start, end)
        } else {
            Ok(pair(self, start, end)?.into_iter().collect())
        }
    }

    /// The pair answer as `(depth, count)` without constructing any trail:
    /// bidirectional DAG counting for an all-path search (`all`), or
    /// distance-only search (`count = 1`) for a single-path search.
    /// Same precondition as [`pair`].
    pub(crate) fn pair_count(&self, start: NodeId, end: NodeId) -> Result<CountOutcome> {
        if self.all {
            self.all_shortest_count(start, end)
        } else {
            Ok(match pair_distance(self, start, end)? {
                Some(depth) => CountOutcome::Some(ShortestCount { depth, count: 1 }),
                None => CountOutcome::None,
            })
        }
    }
}

/// Shortest trail length from `start` to `end` (1 to `max`) without
/// allocating a `Vec<RelId>` trail; `None` when unreachable.
fn pair_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    debug_assert!(
        start != end && s.min <= 1,
        "pair search needs distinct ends and min_hops <= 1"
    );
    if s.max == 0 {
        return Ok(None);
    }
    if s.dir != Direction::Both && s.min >= 1 && s.max <= 3 {
        shallow_distance(s, start, end)
    } else {
        bidir_distance(s, start, end)
    }
}

/// Distance-only counterpart to [`shallow`]: returns `Some(1 | 2 | 3)`
/// without constructing any `Vec<RelId>` trail.
fn shallow_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    let s1 = s.hops(start)?;
    if s1.iter().any(|&(n, _)| n == end) {
        return Ok(Some(1));
    }
    if s.max < 2 {
        return Ok(None);
    }
    let back = s.reversed();
    let t1 = back.hops(end)?;
    let s1 = filter_interior(s, s1)?;
    let t1 = filter_interior(s, t1)?;
    let t1_at: IdMap<NodeId, RelId> = t1.iter().copied().collect();
    if s1
        .iter()
        .any(|&(mid, r1)| t1_at.get(&mid).is_some_and(|&r2| r1 != r2))
    {
        return Ok(Some(2));
    }
    if s.max < 3 {
        return Ok(None);
    }
    let s1_at: IdMap<NodeId, RelId> = s1.iter().copied().collect();
    let (near_search, near, far_at) = if s1.len() <= t1.len() {
        (s.clone(), &s1, &t1_at)
    } else {
        (back, &t1, &s1_at)
    };
    let mut found = false;
    for &(at, r_near) in near {
        near_search.each_hop(at, |n, r2| {
            if !found {
                if let Some(&r_far) = far_at.get(&n) {
                    if r_near != r2 && r2 != r_far && r_near != r_far {
                        found = true;
                    }
                }
            }
            Ok(())
        })?;
        if found {
            return Ok(Some(3));
        }
    }
    Ok(None)
}

/// Distance-only counterpart to [`bidir`]: finds the shortest meet length
/// without calling [`meet_trail`] to materialize the winning trail.
fn bidir_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    let mut borrowed = s.bfs.and_then(|c| c.try_borrow_mut().ok());
    let mut local = BfsScratch::default();
    let allow_dense = borrowed.is_some();
    let scratch: &mut BfsScratch = match borrowed.as_deref_mut() {
        Some(b) => b,
        None => &mut local,
    };
    let span = usize::try_from(s.graph.node_id_bound()).unwrap_or(usize::MAX);
    let (meet, visited) = {
        let BidirBorrow {
            hop_buf,
            front_q,
            back_q,
            front_tree,
            back_tree,
        } = scratch.prepare_bidir(span, allow_dense);
        let mut front = Side::new(s.clone(), start, front_q, front_tree);
        let mut back = Side::new(s.reversed(), end, back_q, back_tree);
        let mut best: Option<usize> = None;
        while let (Some(df), Some(db)) = (front.depth(), back.depth()) {
            let next = u64::from(df) + u64::from(db) + 1;
            if next > u64::from(s.max) || best.is_some_and(|b| next >= b as u64) {
                break;
            }
            let found =
                if (front.layer_edges(), front.q.len()) <= (back.layer_edges(), back.q.len()) {
                    expand_layer(&mut front, &back, hop_buf, best)?
                } else {
                    expand_layer(&mut back, &front, hop_buf, best)?
                };
            if let Some(m) = found {
                best = Some(m.len);
            }
        }
        let visited = front.tree.sparse_len() + back.tree.sparse_len();
        (best.map(|len| len as u32), visited)
    };
    scratch.finish_bidir(visited);
    Ok(meet)
}

/// One shortest trail from `start` to `end`, start first, of length 1 to
/// `max`; `None` when there is none. The only home of the dispatch rule:
/// the shallow intersection for a directed pattern with `min` 1 and `max`
/// ≤ 3, the bidirectional BFS otherwise.
///
/// Precondition: `start` ≠ `end` and `min` ≤ 1. There the first meet at the
/// shortest length is always a trail, which the bidirectional search's stop
/// rule relies on; closed trails go to [`Search::closed`] and larger
/// minimums to enumeration (ADR-0189).
pub(super) fn pair(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    debug_assert!(
        start != end && s.min <= 1,
        "pair search needs distinct ends and min_hops <= 1"
    );
    if s.max == 0 {
        return Ok(None);
    }
    if s.dir != Direction::Both && s.min >= 1 && s.max <= 3 {
        shallow(s, start, end)
    } else {
        bidir(s, start, end)
    }
}

/// ADR-0037: intersect the one-hop sets of both ends, expanding only the
/// smaller one a second step for three hops.
fn shallow(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    let s1 = s.hops(start)?;
    if let Some(&(_, r)) = s1.iter().find(|&&(n, _)| n == end) {
        return Ok(Some(vec![r]));
    }
    if s.max < 2 {
        return Ok(None);
    }
    let back = s.reversed();
    let t1 = back.hops(end)?;
    let s1 = filter_interior(s, s1)?;
    let t1 = filter_interior(s, t1)?;
    let t1_at: IdMap<NodeId, RelId> = t1.iter().copied().collect();
    let two = s1.iter().find_map(|&(mid, r1)| {
        let &r2 = t1_at.get(&mid)?;
        (r1 != r2).then(|| vec![r1, r2])
    });
    if two.is_some() || s.max < 3 {
        return Ok(two);
    }
    let s1_at: IdMap<NodeId, RelId> = s1.iter().copied().collect();
    // Expand the smaller 1-hop side; `from_end` names which side the
    // near walk drives, and the hit site builds one trail near-to-far,
    // reversing it when driven from the end.
    let (near_search, near, far_at, from_end) = if s1.len() <= t1.len() {
        (s.clone(), &s1, &t1_at, false)
    } else {
        (back, &t1, &s1_at, true)
    };
    let mut hit = None;
    for &(at, r_near) in near {
        near_search.each_hop(at, |n, r2| {
            if hit.is_none() {
                if let Some(&r_far) = far_at.get(&n) {
                    // One spelling, near to far; a hit driven from the
                    // end runs start-to-end, so reverse it — uniqueness
                    // is order-independent.
                    let mut trail = [r_near, r2, r_far];
                    if from_end {
                        trail.reverse();
                    }
                    hit = unique_rels(&trail).then(|| trail.to_vec());
                }
            }
            Ok(())
        })?;
        if hit.is_some() {
            break;
        }
    }
    Ok(hit)
}

/// Retain only 1-hop neighbors admitted as interior nodes (no-op when `s.interior`
/// is `None`).
fn filter_interior(s: &Search<'_, '_>, hops: Vec<(NodeId, RelId)>) -> Result<Vec<(NodeId, RelId)>> {
    if !s.filters_interior() {
        return Ok(hops);
    }
    let mut kept = Vec::with_capacity(hops.len());
    for (node, rid) in hops {
        if s.admits_interior(node)? {
            kept.push((node, rid));
        }
    }
    Ok(kept)
}

/// One BFS tree of the bidirectional search, backed by either a
/// generation-stamped dense array or a reusable sparse map from
/// [`BfsScratch`].
struct Side<'s, 'a, 'g> {
    search: Search<'a, 'g>,
    q: &'s mut VecDeque<(NodeId, u32)>,
    tree: TreeView<'s>,
    /// Lazily computed edge-degree sum of the current frontier layer,
    /// invalidated when the layer is expanded so unexpanded terminal layers
    /// never pay adjacency lookups.
    frontier_edges: Option<usize>,
}

impl<'s, 'a, 'g> Side<'s, 'a, 'g> {
    fn new(
        search: Search<'a, 'g>,
        origin: NodeId,
        q: &'s mut VecDeque<(NodeId, u32)>,
        mut tree: TreeView<'s>,
    ) -> Self {
        q.push_back((origin, 0));
        tree.insert_root(origin);
        Self {
            search,
            q,
            tree,
            frontier_edges: None,
        }
    }

    /// Depth of the layer to expand next.
    fn depth(&self) -> Option<u32> {
        self.q.front().map(|&(_, d)| d)
    }

    /// Total edge degree of the next layer to expand, computed once per
    /// actually compared layer under a single held `AdjReadGuards`.
    fn layer_edges(&mut self) -> usize {
        if let Some(edges) = self.frontier_edges {
            return edges;
        }
        let Some(layer) = self.depth() else {
            return 0;
        };
        let edges = self.search.frontier_edges(
            self.q
                .iter()
                .take_while(|&&(_, d)| d == layer)
                .map(|&(node, _)| node),
        );
        self.frontier_edges = Some(edges);
        edges
    }
}

/// The tree trail from the origin to `at`, origin first.
fn trail_to(tree: &TreeView<'_>, at: NodeId) -> Vec<RelId> {
    const OWN_TREE: &str = "trail_to: node of the search's own tree";
    // The depth is the trail's length: one exact allocation, no regrowth.
    let (depth, mut link) = tree.get(at).expect(OWN_TREE);
    let mut trail = Vec::with_capacity(depth as usize);
    while let Some((prev, rid)) = link {
        trail.push(rid);
        link = tree.get(prev).expect(OWN_TREE).1;
    }
    trail.reverse();
    trail
}

/// The relationship `at`'s tree trail ends with. On a shortest-path tree
/// the trail is a simple path, so this is the only relationship of it that
/// touches `at`.
fn parent_rel(tree: &TreeView<'_>, at: NodeId) -> Option<RelId> {
    tree.get(at).and_then(|(_, p)| p).map(|(_, rid)| rid)
}

/// ADR-0034: BFS from both ends, always expanding the side with the
/// smaller frontier layer.
fn bidir(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    let mut borrowed = s.bfs.and_then(|c| c.try_borrow_mut().ok());
    let mut local = BfsScratch::default();
    let allow_dense = borrowed.is_some();
    let scratch: &mut BfsScratch = match borrowed.as_deref_mut() {
        Some(b) => b,
        None => &mut local,
    };
    let span = usize::try_from(s.graph.node_id_bound()).unwrap_or(usize::MAX);
    let (meet, visited) = {
        let BidirBorrow {
            hop_buf,
            front_q,
            back_q,
            front_tree,
            back_tree,
        } = scratch.prepare_bidir(span, allow_dense);
        let mut front = Side::new(s.clone(), start, front_q, front_tree);
        let mut back = Side::new(s.reversed(), end, back_q, back_tree);
        let mut meet: Option<Vec<RelId>> = None;
        // Every layer below both heads is finished, so some split of every
        // trail of length ≤ df + db was already checked as a meet. With start
        // ≠ end and min_hops ≤ 1 the split of a shortest path is always
        // accepted (its two tree halves are node-disjoint), so once df + db + 1
        // reaches the meet no later layer can beat it.
        while let (Some(df), Some(db)) = (front.depth(), back.depth()) {
            // The next joining relationship makes a trail of df + db + 1. Past
            // max_hops it cannot be legal; do not walk the other max-hop ball.
            let next = u64::from(df) + u64::from(db) + 1;
            if next > u64::from(s.max) || meet.as_ref().is_some_and(|m| next >= m.len() as u64) {
                break;
            }
            let best = meet.as_ref().map(Vec::len);
            if (front.layer_edges(), front.q.len()) <= (back.layer_edges(), back.q.len()) {
                // Front expanded: its tree holds the start half of the trail.
                if let Some(m) = expand_layer(&mut front, &back, hop_buf, best)? {
                    meet = Some(meet_trail(
                        &front.tree,
                        m.side_at,
                        m.rid,
                        &back.tree,
                        m.other_at,
                    ));
                }
            } else {
                // Back expanded: its tree holds the end half of the trail.
                if let Some(m) = expand_layer(&mut back, &front, hop_buf, best)? {
                    meet = Some(meet_trail(
                        &front.tree,
                        m.other_at,
                        m.rid,
                        &back.tree,
                        m.side_at,
                    ));
                }
            }
        }
        let visited = front.tree.sparse_len() + back.tree.sparse_len();
        (meet, visited)
    };
    scratch.finish_bidir(visited);
    Ok(meet)
}

/// A meet of the two searches, recorded un-oriented by the expansion that
/// found it: its length, the node of the expanded side it joins from, the
/// joining relationship, and the node of the other side it joins at.
struct Meet {
    len: usize,
    side_at: NodeId,
    rid: RelId,
    other_at: NodeId,
}

/// The start → end trail through a meet: the front tree's trail to
/// `front_at`, the joining relationship, then the back tree's trail to
/// `back_at` read backwards.
fn meet_trail(
    front: &TreeView<'_>,
    front_at: NodeId,
    rid: RelId,
    back: &TreeView<'_>,
    back_at: NodeId,
) -> Vec<RelId> {
    let mut trail = trail_to(front, front_at);
    trail.push(rid);
    let mut rest = trail_to(back, back_at);
    rest.reverse();
    trail.extend(rest);
    trail
}

/// Expand `side`'s next layer, returning the best meet it found: one
/// strictly shorter than `best` (the current best meet's length), recorded
/// un-oriented — the caller knows which side it expanded and assembles the
/// trail.
fn expand_layer(
    side: &mut Side<'_, '_, '_>,
    other: &Side<'_, '_, '_>,
    hop_buf: &mut HopBuf,
    best: Option<usize>,
) -> Result<Option<Meet>> {
    let Some(layer) = side.depth() else {
        return Ok(None);
    };
    let max = side.search.max;
    let Side {
        search,
        q,
        tree,
        frontier_edges,
    } = side;
    *frontier_edges = None;
    let mut meet = None;
    while let Some(&(cur, d)) = q.front() {
        if d != layer {
            break;
        }
        q.pop_front();
        let cur_parent = parent_rel(tree, cur);
        search.each_hop_with_buf(hop_buf, cur, |next, rid| {
            if cur_parent == Some(rid) {
                return Ok(());
            }
            if let Some((od, _)) = other.tree.get(next) {
                let len = (layer + 1) as usize + od as usize;
                let gate = meet.as_ref().map_or(best, |m: &Meet| Some(m.len));
                if parent_rel(&other.tree, next) != Some(rid)
                    && len <= max as usize
                    && gate.is_none_or(|b| len < b)
                {
                    // Reordering keeps a trail's relationships, so the
                    // un-oriented halves settle uniqueness here.
                    let trail =
                        [trail_to(tree, cur), vec![rid], trail_to(&other.tree, next)].concat();
                    if unique_rels(&trail) {
                        meet = Some(Meet {
                            len,
                            side_at: cur,
                            rid,
                            other_at: next,
                        });
                    }
                }
            }
            if tree.try_insert_with(next, layer + 1, Some((cur, rid)), || {
                search.admits_interior(next)
            })? {
                q.push_back((next, layer + 1));
            }
            Ok(())
        })?;
    }
    Ok(meet)
}
