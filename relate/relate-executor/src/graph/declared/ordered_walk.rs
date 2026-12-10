//! A range index's postings in key order, one bucket at a time: the source
//! behind an `ORDER BY n.p … LIMIT` window that stops reading once it is
//! full (ADR-0853). A cursor, not a collection — each step copies one
//! bucket's ids under the pair's guard and releases it before any node
//! read, so transient memory is one bucket (ADR-0555).
//!
//! Postings are a superset of the truth (every version of every candidate,
//! deleted ids included), so each id is checked against the statement's
//! snapshot before it is offered: the node carries the label at `ts` and
//! its property still hashes to the bucket's key. A node posted under two
//! keys passes under exactly one — its snapshot value's — so no id is
//! offered twice. The walk answers only when the order map is complete and
//! both its ends are the same `Int` or `String` key variant
//! ([`RangeIndex::answers_extremum`]), the one condition under which the
//! key order is the `ORDER BY` order.

use relate_core::NodeId;

use super::order::{order_key, Extremum, OrderKey};
use crate::graph::*;

/// A position in one range index's key order at a snapshot.
pub(crate) struct OrderedPostedWalk {
    pair: (u32, u32),
    ts: u64,
    direction: Extremum,
    /// The last key whose bucket was handed out; `None` before the first.
    at: Option<OrderKey>,
}

/// What one step of an [`OrderedPostedWalk`] found.
pub(crate) enum WalkStep {
    /// The live ids of the next non-empty bucket, ascending by id.
    Bucket(Vec<NodeId>),
    /// The key order is exhausted: every posted node was offered.
    Exhausted,
    /// The index pair no longer exists (dropped mid-walk): the walk cannot
    /// say what it still owes, so it is neither exhausted nor resumable.
    Gone,
}

impl Graph {
    /// `(label, key)`'s declared range index pair when it can answer in key
    /// order (see the module doc) — the whole eligibility question of an
    /// [`OrderedPostedWalk`], so a caller that only asks it builds no walk.
    pub(crate) fn ordered_posted_pair(&self, label: &str, key: &str) -> Option<(u32, u32)> {
        let pair = self.string_pair_id(label, key)?;
        if !self.drain_range_pair(pair.0, pair.1) {
            return None;
        }
        self.indexes
            .range_pairs
            .get(&pair)?
            .answers_extremum()
            .then_some(pair)
    }

    /// A walk over `(label, key)`'s declared range index in ascending (or
    /// `Max`-first) key order at `ts`. `None` when the store has no such
    /// index or it cannot answer in key order (see the module doc); never
    /// builds a pair.
    pub(crate) fn ordered_posted_walk_at(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
    ) -> Option<OrderedPostedWalk> {
        let pair = self.ordered_posted_pair(label, key)?;
        Some(OrderedPostedWalk {
            pair,
            ts,
            direction,
            at: None,
        })
    }

    /// The next non-empty bucket, its live ids ascending by id — the order a
    /// stable sort over the id-ordered scan gives ties — and the walk moved
    /// past it. A bucket whose every id is stale at `ts` steps to its
    /// neighbor.
    pub(crate) fn next_ordered_bucket_at(&self, walk: &mut OrderedPostedWalk) -> WalkStep {
        let pairs = &self.indexes.range_pairs;
        loop {
            // The guard is held for the step only, never across node reads:
            // the key and the ids are copied out under it.
            let (key, ids): (OrderKey, Vec<NodeId>) = {
                let Some(st) = pairs.get(&walk.pair) else {
                    return WalkStep::Gone;
                };
                let Some((key, postings)) = st.step_from(walk.at.as_ref(), walk.direction) else {
                    return WalkStep::Exhausted;
                };
                (key.clone(), postings.copy_ids())
            };
            let mut live: Vec<NodeId> = ids
                .into_iter()
                .filter(|id| {
                    self.labeled_prop_at(*id, walk.pair, walk.ts, |v| {
                        order_key(v).as_ref() == Some(&key)
                    })
                    .is_some()
                })
                .collect();
            walk.at = Some(key);
            if !live.is_empty() {
                live.sort_unstable();
                return WalkStep::Bucket(live);
            }
        }
    }
}
