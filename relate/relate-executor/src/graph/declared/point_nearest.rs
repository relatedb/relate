//! Streaming nearest-neighbour walk over the POINT index's R*-tree: a
//! best-first queue with a lower bound per branch and the engine's own
//! distance per leaf, offered one bounded band at a time (REL8-3564).
//! It serves only finite Cartesian-2D origins and declines the statement to
//! the interpreter otherwise.
//!
//! A band is every pending leaf whose exact distance is below the queue's
//! next lower bound, sorted by (distance, tie, ascending id) — the order the
//! interpreter's `ORDER BY distance, tie` window produces. Leaves tied at one
//! distance are held until no queued bound can still reach that distance, so
//! a tie's order is decided across the whole tie, never by pop order.
//!
//! Staleness model: the tree is maintained by the pair's dirty drain, which
//! runs before every walk, so it holds each live node's live position.
//! The only entries it can hold wrongly are those of nodes that died without
//! dirty-marking the pair (a delete, a label or property removal); the walk
//! revalidates every leaf it returns against the snapshot and skips any that
//! fails. No edit disables the walk.

use std::collections::BTreeMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, PointValue, Result, Value};
use relate_names::{LabelId, PropKeyId};
use rstar::{ParentNode, RTreeNode};

use super::{PointIndex, PointLeaf};
use crate::consumer::BatchFlow;
use crate::spatial::{distance_between, finite_cartesian_2d, pythagoras};

/// Remembered dead leaves that trigger unposting them.
const PURGE_AT: usize = 256;
/// Parent bounds shrink by this factor: the engine's scaled norm is not
/// exactly monotone in the last bit, a lower bound must never exceed it.
const BOUND_SLACK: f64 = 1.0 - 1e-12;

/// What a returned leaf is at the query snapshot.
enum LeafState {
    /// Live, at the posted position, ordered by the engine's distance core.
    Matches,
    /// Live but not orderable at the posted position (another CRS, a 3D
    /// point, a non-point, or a value moved since the drain posted it):
    /// skipped for this query, never remembered, still posted for the seeks.
    NotComparable,
    /// No longer a member with a value: unpostable.
    Dead,
    /// The engine's distance raises on it: the scan's error must surface, so
    /// the walk declines.
    Raises,
}

/// One streamed page's outcome.
#[derive(Debug)]
pub(crate) enum NearestOutcome {
    /// The consumer stopped the stream (its page is full).
    Stopped,
    /// The tree ran out of comparable leaves; the caller must answer the
    /// remaining rows (all with a null distance) through the interpreter.
    Exhausted,
    /// The walk cannot serve this view: a malformed Cartesian point, a write
    /// since the caller's epoch, or a leaf whose distance raises. The
    /// interpreter answers the statement.
    Declined,
}

/// One nearest lookup: the pair, the snapshot it is read at, the origin, the
/// tie key, and the write epoch the caller read before its exact-view check.
pub(crate) struct NearestRequest<'a> {
    pub(crate) lid: LabelId,
    pub(crate) kid: PropKeyId,
    pub(crate) ts: u64,
    pub(crate) origin: &'a PointValue,
    pub(crate) tie: Option<PropKeyId>,
    pub(crate) epoch: u64,
}

/// One leaf finalised at `dist`, ordered by its tie value then node id.
struct Pending {
    id: NodeId,
    dist: f64,
    tie: Value,
}

impl crate::graph::Graph {
    /// The key id when the pair can order by distance: a POINT index over
    /// `(lid, key)`, drained and built. A value of another type, or none,
    /// gives a null distance (sorted last, and a full page of real distances
    /// never reaches it), so no totality proof over the label is needed.
    pub(crate) fn nearest_point_pair(&self, lid: LabelId, key: &str) -> Option<PropKeyId> {
        let kid = self.prop_key_id(key)?;
        if !self.drain_pair(&self.indexes.point_pairs, lid, kid) {
            return None;
        }
        self.indexes.point_pairs.get(&(lid, kid))?.tree.as_built()?;
        Some(kid)
    }

    /// Stream the live points of the request's pair in increasing distance
    /// from its origin, each band ordered by its tie key (a direct property;
    /// `None` orders by node id) then ascending id, handing every served id
    /// to `on_leaf` until it stops or the tree runs out. The request's epoch
    /// is the write epoch the caller read before its exact-view check; a
    /// write since then, or a commit that moved past the request's snapshot,
    /// means the page cannot be trusted, so the walk declines. Reads one node
    /// per leaf examined and counts one index read per served page
    /// (ADR-0957).
    pub(crate) fn stream_nearest(
        &self,
        request: NearestRequest<'_>,
        on_leaf: &mut dyn FnMut(NodeId) -> Result<BatchFlow>,
    ) -> Result<NearestOutcome> {
        if !finite_cartesian_2d(request.origin) {
            return Ok(NearestOutcome::Declined);
        }
        // The walk reads the tree the pair's drain maintains: establish that
        // precondition here, not in the caller.
        if !self.drain_pair(&self.indexes.point_pairs, request.lid, request.kid) {
            return Ok(NearestOutcome::Declined);
        }
        // A write since the caller's epoch may have moved a posted position;
        // the page cannot be trusted, so the interpreter serves.
        if self.write_epoch_snapshot() != request.epoch {
            return Ok(NearestOutcome::Declined);
        }
        let lookup = request;
        let walked = {
            let Some(st) = self.indexes.point_pairs.get(&(lookup.lid, lookup.kid)) else {
                return Ok(NearestOutcome::Declined);
            };
            // Holding the pair's read guard keeps a concurrent drain out for
            // the whole walk; a write that slipped in before the guard moved
            // the epoch past the caller's, so the walk declines. A commit
            // that landed entirely between the caller's exact-view check and
            // this guard leaves the tree at a newer state than `ts`: the
            // snapshot is no longer the latest commit, so the walk declines.
            if self.write_epoch_snapshot() != lookup.epoch || self.commit_ts() != lookup.ts {
                return Ok(NearestOutcome::Declined);
            }
            // A malformed Cartesian-2D point makes a scan raise: the scan must
            // run to raise it, wherever the walk would have looked.
            if st.has_malformed_cartesian_2d {
                return Ok(NearestOutcome::Declined);
            }
            let Some(tree) = st.tree.as_built() else {
                return Ok(NearestOutcome::Declined);
            };
            let mut walk = Walk::new(lookup.origin);
            walk.enqueue_children(tree.root(), &st)?;
            self.drive_walk(&mut walk, &st, &lookup, on_leaf)?
        };

        self.refresh_dead_leaves(&lookup, &walked.dead);
        // One served page is one read (ADR-0957). A walk that emitted a
        // prefix and then declined is not a served page: the interpreter
        // answers the statement and the index did not.
        if walked.served > 0 && matches!(walked.outcome, NearestOutcome::Stopped) {
            self.record_point_read(lookup.lid, lookup.kid);
        }
        Ok(walked.outcome)
    }

    /// Classify one returned leaf from the one snapshot read of its node. A
    /// point is comparable exactly when the engine's own distance core orders
    /// it against the origin.
    fn leaf_state(&self, leaf: &PointLeaf, lookup: &NearestRequest<'_>) -> LeafState {
        match self.raw_node_value(leaf.id, &[lookup.lid], lookup.kid, lookup.ts) {
            None => LeafState::Dead,
            Some(Value::Point(p)) if [p.x, p.y] != leaf.pos => LeafState::NotComparable,
            Some(Value::Point(p)) => match distance_between(&p, lookup.origin) {
                Ok(Some(_)) => LeafState::Matches,
                Ok(None) => LeafState::NotComparable,
                Err(_) => LeafState::Raises,
            },
            Some(_) => LeafState::NotComparable,
        }
    }

    /// One best-first walk, emitting each finalised band to `on_leaf`.
    fn drive_walk(
        &self,
        walk: &mut Walk<'_>,
        st: &PointIndex,
        lookup: &NearestRequest<'_>,
        on_leaf: &mut dyn FnMut(NodeId) -> Result<BatchFlow>,
    ) -> Result<Walked> {
        let mut served = 0usize;
        loop {
            let Some((_, node)) = walk.queue.pop_first() else {
                // The tree is exhausted: every remaining comparable leaf is
                // pending, the rest of the answer has a null distance.
                let outcome = match walk.flush_pending(on_leaf, &mut served)? {
                    Flushed::Stopped => NearestOutcome::Stopped,
                    Flushed::All => NearestOutcome::Exhausted,
                };
                return Ok(walked(outcome, walk, served));
            };
            walk.popped()?;
            match node {
                RTreeNode::Parent(next) => walk.enqueue_children(next, st)?,
                RTreeNode::Leaf(leaf) => {
                    crate::ctx::count_node_reads(1);
                    match self.leaf_state(leaf, lookup) {
                        LeafState::Matches => {
                            let dist = pythagoras(&leaf.pos, &walk.pos);
                            let tie = tie_value(self, leaf, lookup, lookup.tie);
                            walk.push_pending(leaf.id, dist, tie)?;
                        }
                        LeafState::Raises => {
                            return Ok(walked(NearestOutcome::Declined, walk, served))
                        }
                        LeafState::Dead => walk.push_dead(leaf.id)?,
                        // Live but not orderable here: skipped, never
                        // remembered (the seek still serves it).
                        LeafState::NotComparable => {}
                    }
                }
            }
            // A pending leaf is final once the queue's next lower bound is
            // strictly greater than its distance: no unseen leaf can reach it.
            if let Some(((bits, _), _)) = walk.queue.first_key_value() {
                let watermark = f64::from_bits(*bits);
                if matches!(
                    walk.flush_below(watermark, on_leaf, &mut served)?,
                    Flushed::Stopped
                ) {
                    return Ok(walked(NearestOutcome::Stopped, walk, served));
                }
            }
        }
    }

    /// Remember and unpost the dead leaves this page found. Either changes
    /// what the next walk sees — a remembered leaf is skipped, an unposted one
    /// is gone.
    fn refresh_dead_leaves(&self, lookup: &NearestRequest<'_>, dead: &[NodeId]) {
        if dead.is_empty() {
            return;
        }
        // A dead verdict is "not visible at `ts`": it is a fact about the
        // index only when `ts` is the latest state and no write ran since.
        if lookup.ts == self.commit_ts() && self.write_epoch_snapshot() == lookup.epoch {
            if let Some(mut st) = self.indexes.point_pairs.get_mut(&(lookup.lid, lookup.kid)) {
                for &id in dead {
                    if !st.dirty.contains(&id) {
                        st.nearest_stale.insert(id);
                    }
                }
            }
        }
        self.unpost_dead_leaves(lookup);
    }

    /// Unpost the remembered dead leaves once enough are remembered, unless a
    /// reader pinned to an older snapshot may still see them (unposting is
    /// final; it is retried by the next walk once none is).
    fn unpost_dead_leaves(&self, lookup: &NearestRequest<'_>) {
        let due = self
            .indexes
            .point_pairs
            .get(&(lookup.lid, lookup.kid))
            .is_some_and(|st| st.unposting_due());
        if !due || self.gc_horizon() < self.commit_ts() {
            return;
        }
        if let Some(mut st) = self.indexes.point_pairs.get_mut(&(lookup.lid, lookup.kid)) {
            st.purge_stale_leaves();
        }
    }
}

/// The facts a finished walk carries out: its outcome, the dead leaves it
/// found (to remember and unpost), and how many ids it served.
struct Walked {
    outcome: NearestOutcome,
    dead: Vec<NodeId>,
    served: usize,
}

fn walked(outcome: NearestOutcome, walk: &mut Walk<'_>, served: usize) -> Walked {
    Walked {
        outcome,
        dead: std::mem::take(&mut walk.dead),
        served,
    }
}

/// The tie value of one served leaf: its direct property, or its id.
fn tie_value(
    graph: &crate::graph::Graph,
    leaf: &PointLeaf,
    lookup: &NearestRequest<'_>,
    tie: Option<PropKeyId>,
) -> Value {
    match tie {
        Some(tie) => graph
            .raw_node_value(leaf.id, &[lookup.lid], tie, lookup.ts)
            .unwrap_or(Value::Null),
        None => Value::Int(leaf.id),
    }
}

enum Flushed {
    All,
    Stopped,
}

fn emit_band(
    mut band: Vec<Pending>,
    on_leaf: &mut dyn FnMut(NodeId) -> Result<BatchFlow>,
    served: &mut usize,
) -> Result<Flushed> {
    band.sort_by(|a, b| {
        a.dist
            .total_cmp(&b.dist)
            .then_with(|| a.tie.order_by_cmp(&b.tie))
            .then_with(|| a.id.cmp(&b.id))
    });
    for leaf in band {
        // This leaf is served before the caller decides whether its page is
        // full — the one that fills the page counts.
        *served += 1;
        if matches!(on_leaf(leaf.id)?, BatchFlow::Stop) {
            return Ok(Flushed::Stopped);
        }
    }
    Ok(Flushed::All)
}

impl PointIndex {
    /// Whether enough dead leaves are remembered to unpost them.
    fn unposting_due(&self) -> bool {
        self.nearest_stale.len() >= PURGE_AT
    }

    /// The refresh: once enough dead leaves are remembered, unpost them from
    /// the tree for good, so a delete-heavy workload costs a bounded number
    /// of walks, not every walk after it. A dead node that is dirty again may
    /// be live; it stays until its drain decides.
    fn purge_stale_leaves(&mut self) -> bool {
        if !self.unposting_due() {
            return false;
        }
        let dead: Vec<NodeId> = self
            .nearest_stale
            .iter()
            .copied()
            .filter(|id| !self.dirty.contains(id))
            .collect();
        let unposted = !dead.is_empty();
        for id in dead {
            super::point_remove_node(self, id);
        }
        unposted
    }
}

/// One queued tree entry: its lower-bound sort key and the tree node.
type Queued<'t> = ((u64, usize), &'t RTreeNode<PointLeaf>);

/// One best-first walk's state: the origin, the queue, the dead leaves it
/// found, and the finalised-but-unordered band awaiting its watermark. The
/// queue is the tree frontier and the band is one distance, so neither grows
/// with the rows a filter above the walk drops. The live retained bytes are
/// re-charged to the workspace meter on every change (a pop or a flush
/// releases), so a long stream costs what it holds, never a running total.
struct Walk<'t> {
    pos: [f64; 2],
    /// The queue key's monotonic tiebreak; it only orders equal bounds.
    sequence: usize,
    queue: BTreeMap<(u64, usize), &'t RTreeNode<PointLeaf>>,
    dead: Vec<NodeId>,
    pending: Vec<Pending>,
    /// The band's smallest distance: nothing is ready while it is at or past
    /// the watermark, so the common pop costs one comparison, not a scan.
    pending_min: f64,
    charge: WorkspaceCharge,
}

impl<'t> Walk<'t> {
    fn new(origin: &PointValue) -> Self {
        Self {
            pos: [origin.x, origin.y],
            sequence: 0,
            queue: BTreeMap::new(),
            dead: Vec::new(),
            pending: Vec::new(),
            pending_min: f64::INFINITY,
            charge: WorkspaceCharge::empty(),
        }
    }

    /// The bytes this walk holds right now: the queue frontier, the distance
    /// band and the dead burst.
    fn retained_bytes(&self) -> u64 {
        (self.queue.len() * std::mem::size_of::<Queued<'_>>()
            + self.pending.len() * std::mem::size_of::<Pending>()
            + self.dead.len() * std::mem::size_of::<NodeId>()) as u64
    }

    /// Move the workspace charge to the live retained size (a refusal is the
    /// statement memory meter's typed error, so a band that outgrows the
    /// budget fails the statement instead of the process).
    fn settle_charge(&mut self) -> Result<()> {
        let retained = self.retained_bytes();
        self.charge.resize_with(|| retained)?;
        #[cfg(test)]
        PEAK_RETAINED.with(|peak| peak.set(peak.get().max(retained)));
        Ok(())
    }

    /// Queue `parent`'s children under their bounds.
    fn enqueue_children(
        &mut self,
        parent: &'t ParentNode<PointLeaf>,
        st: &PointIndex,
    ) -> Result<()> {
        for child in parent.children() {
            // A leaf the index already remembers dead costs the loop, not the
            // walk.
            if matches!(child, RTreeNode::Leaf(leaf) if st.nearest_stale.contains(&leaf.id)) {
                continue;
            }
            self.sequence += 1;
            let bound = match child {
                RTreeNode::Parent(p) => {
                    let gap = p.envelope().min_point(&self.pos);
                    let axis = (gap[0] - self.pos[0])
                        .abs()
                        .max((gap[1] - self.pos[1]).abs());
                    // Both are lower bounds; the norm is the tighter.
                    axis.max(pythagoras(&gap, &self.pos) * BOUND_SLACK)
                }
                RTreeNode::Leaf(leaf) => pythagoras(&leaf.pos, &self.pos),
            };
            // Nonnegative distances sort in bit order. The sequence number
            // keeps equal bounds separate, including duplicates.
            self.queue.insert((bound.to_bits(), self.sequence), child);
        }
        self.settle_charge()
    }

    /// Hold one comparable leaf in the current distance band.
    fn push_pending(&mut self, id: NodeId, dist: f64, tie: Value) -> Result<()> {
        self.pending.push(Pending { id, dist, tie });
        self.pending_min = self.pending_min.min(dist);
        #[cfg(test)]
        PEAK_PENDING.with(|peak| peak.set(peak.get().max(self.pending.len())));
        self.settle_charge()
    }

    /// Record one dead leaf for the refresh. A delete burst makes this set
    /// proportional to the burst, the price of unposting it in one walk: the
    /// set is a charged breaker (ADR-0555) and is released with the walk.
    fn push_dead(&mut self, id: NodeId) -> Result<()> {
        self.dead.push(id);
        self.settle_charge()
    }

    /// Drop the popped queue entry from the charge.
    fn popped(&mut self) -> Result<()> {
        self.settle_charge()
    }

    /// Re-derive the band's minimum after a drain.
    fn recompute_pending_min(&mut self) {
        self.pending_min = f64::INFINITY;
        for pending in &self.pending {
            #[cfg(test)]
            PENDING_SCANS.with(|scans| scans.set(scans.get() + 1));
            self.pending_min = self.pending_min.min(pending.dist);
        }
    }

    /// Offer every pending leaf strictly below `watermark` in answer order.
    fn flush_below(
        &mut self,
        watermark: f64,
        on_leaf: &mut dyn FnMut(NodeId) -> Result<BatchFlow>,
        served: &mut usize,
    ) -> Result<Flushed> {
        // The common pop: nothing in the band can be final yet.
        if self.pending.is_empty() || self.pending_min >= watermark {
            return Ok(Flushed::All);
        }
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            #[cfg(test)]
            PENDING_SCANS.with(|scans| scans.set(scans.get() + 1));
            if self.pending[i].dist < watermark {
                ready.push(self.pending.swap_remove(i));
            } else {
                i += 1;
            }
        }
        self.recompute_pending_min();
        self.settle_charge()?;
        emit_band(ready, on_leaf, served)
    }

    /// The queue-empty arm: every remaining pending leaf is final.
    fn flush_pending(
        &mut self,
        on_leaf: &mut dyn FnMut(NodeId) -> Result<BatchFlow>,
        served: &mut usize,
    ) -> Result<Flushed> {
        let ready = std::mem::take(&mut self.pending);
        self.pending_min = f64::INFINITY;
        self.settle_charge()?;
        if ready.is_empty() {
            return Ok(Flushed::All);
        }
        emit_band(ready, on_leaf, served)
    }
}

#[cfg(test)]
thread_local! {
    /// The largest distance band and live retained size one walk held, and
    /// the elements the band flushes examined: the retained state is sized by
    /// the tie at one distance, never by the rows a filter above dropped.
    static PEAK_PENDING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PEAK_RETAINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PENDING_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_walk_peaks() {
    PEAK_PENDING.with(|p| p.set(0));
    PEAK_RETAINED.with(|p| p.set(0));
    PENDING_SCANS.with(|p| p.set(0));
}

#[cfg(test)]
pub(crate) fn peak_band() -> usize {
    PEAK_PENDING.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn peak_retained() -> u64 {
    PEAK_RETAINED.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn pending_scans() -> usize {
    PENDING_SCANS.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::super::point_insert;
    use super::*;

    #[test]
    fn a_malformed_cartesian_point_is_flagged_for_the_walk_to_decline_on() {
        let mut st = PointIndex::default();
        point_insert(&mut st, 1, 7203, 1.0, 0.0, None);
        assert!(!st.has_malformed_cartesian_2d);
        point_insert(&mut st, 99, 7203, 500.0, 0.0, Some(1.0));
        assert!(st.has_malformed_cartesian_2d);
    }
}

#[cfg(test)]
mod heading_tests {
    use super::*;
    use crate::exec::test_support::exec_autocommit;
    use crate::graph::Graph;

    fn place_store(n: usize, index: &str) -> Graph {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1,{n}) AS i CREATE (:Place {{i:i, \
                 p:point({{x:toFloat(i),y:0.0}})}})"
            ),
        )
        .unwrap();
        exec_autocommit(&g, index).unwrap();
        g
    }

    fn request<'a>(g: &Graph, origin: &'a PointValue) -> NearestRequest<'a> {
        NearestRequest {
            lid: g.label_id("Place").expect("label"),
            kid: g.prop_key_id("p").expect("key"),
            ts: g.commit_ts(),
            origin,
            tie: None,
            epoch: g.write_epoch_snapshot(),
        }
    }

    /// The retained distance band is one tie group whatever a filter above
    /// the walk drops: the operator keeps no per-row state.
    #[test]
    fn the_band_is_independent_of_the_rows_a_filter_drops() {
        for n in [200usize, 5_000] {
            let g = place_store(n, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)");
            reset_walk_peaks();
            let origin = PointValue::cartesian_2d(0.0, 0.0);
            let req = request(&g, &origin);
            let mut to_drop = n - 3;
            let mut served = 0usize;
            let mut on_leaf = |_id: NodeId| -> Result<BatchFlow> {
                if to_drop > 0 {
                    to_drop -= 1;
                } else {
                    served += 1;
                }
                Ok(BatchFlow::Continue)
            };
            let outcome = g.stream_nearest(req, &mut on_leaf).unwrap();
            assert!(matches!(outcome, NearestOutcome::Exhausted), "n={n}");
            assert_eq!(served, 3, "n={n}");
            assert_eq!(peak_band(), 1, "the band grew with dropped rows at n={n}");
            // The charge tracks live state: the frontier and the one-row
            // band, never a running total over the {n} rows the filter above
            // dropped (which would be tens of kilobytes per thousand rows).
            assert!(
                peak_retained() < 128 * 1024,
                "live retained state grew with the stream at n={n}: {} bytes",
                peak_retained()
            );
        }
    }

    /// A distance tie bigger than the statement budget stops on the
    /// workspace meter's refused charge — a typed limit error, not growth.
    #[test]
    fn a_huge_tie_band_stops_on_the_workspace_meter() {
        let g = place_store_tied(20_000);
        let mut ledger = crate::test_support::capped_ledger(32 * 1024);
        let error = relate_core::tokens::with_installed_ledger(&mut ledger, || {
            let origin = PointValue::cartesian_2d(0.0, 0.0);
            let req = request(&g, &origin);
            let mut on_leaf = |_id: NodeId| -> Result<BatchFlow> { Ok(BatchFlow::Continue) };
            g.stream_nearest(req, &mut on_leaf)
        })
        .expect_err("a band past the budget is refused");
        crate::test_support::assert_pool_refusal(error);
    }

    /// The band's flush examines each held leaf about once, never once per
    /// queue pop: a huge tie is linear, not quadratic.
    #[test]
    fn the_band_flush_is_linear_in_the_band() {
        const N: usize = 20_000;
        let g = place_store_tied(N);
        reset_walk_peaks();
        let origin = PointValue::cartesian_2d(0.0, 0.0);
        let req = request(&g, &origin);
        let mut served = 0usize;
        let mut on_leaf = |_id: NodeId| -> Result<BatchFlow> {
            served += 1;
            Ok(BatchFlow::Continue)
        };
        let outcome = g.stream_nearest(req, &mut on_leaf).unwrap();
        assert!(matches!(outcome, NearestOutcome::Exhausted));
        assert_eq!(served, N);
        assert_eq!(peak_band(), N, "the one tie is held whole");
        assert!(
            pending_scans() <= 2 * N + 64,
            "the band was rescanned per pop: {} element scans for {N} leaves",
            pending_scans()
        );
    }

    /// `n` points at one position: one unbounded distance tie.
    fn place_store_tied(n: usize) -> Graph {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1,{n}) AS i CREATE (:Place {{i:i, \
                 p:point({{x:0.0,y:0.0}})}})"
            ),
        )
        .unwrap();
        exec_autocommit(&g, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)").unwrap();
        g
    }
}
