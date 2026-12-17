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

use std::cmp::Ordering;

use relate_core::{NodeId, Value};

use super::order::{order_key, Extremum, OrderKey};
use crate::graph::*;

/// Optional starting cursor for an [`OrderedPostedWalk`].
///
/// Only `Int` and `String` values that match the index's single-variant key
/// family seed the walk; any other value falls back to [`Self::Open`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrderedWalkStart {
    /// Start at the index's `extremum` end (first key for `Min`, last for `Max`).
    Open,
    /// Start strictly past the given key (`>` for `Min`, `<` for `Max`).
    Exclusive(Value),
    /// Start at or past the given key (`>=` for `Min`, `<=` for `Max`).
    Inclusive(Value),
}

impl OrderedWalkStart {
    /// Build a cursor from a comparison bound when `value` belongs to a
    /// single-variant key family (`Int` or `String`) an extremum-capable range
    /// index can seek from.
    pub(crate) fn from_bound(value: Value, inclusive: bool) -> Option<Self> {
        match value {
            Value::Int(_) | Value::String(_) => Some(if inclusive {
                Self::Inclusive(value)
            } else {
                Self::Exclusive(value)
            }),
            _ => None,
        }
    }

    /// The bound's `(value, inclusive)` parts, or `None` when [`Self::Open`].
    fn parts(&self) -> Option<(&Value, bool)> {
        match self {
            Self::Open => None,
            Self::Exclusive(v) => Some((v, false)),
            Self::Inclusive(v) => Some((v, true)),
        }
    }

    /// Whether `self` and `other` agree on their single-variant extremum key
    /// family (`Int` or `String`), or at least one end is [`Self::Open`].
    pub(crate) fn same_family(&self, other: &Self) -> bool {
        match (self.parts(), other.parts()) {
            (Some((a, _)), Some((b, _))) => match (order_key(a), order_key(b)) {
                (Some(ak), Some(bk)) => ak.same_extremum_family(&bk),
                _ => false,
            },
            _ => true,
        }
    }

    /// Resolve this bound into a [`WalkCursor`], or `None` if its value has no
    /// order key.
    fn to_cursor(&self) -> Option<WalkCursor> {
        match self.parts() {
            None => Some(WalkCursor::Open),
            Some((v, false)) => Some(WalkCursor::Exclusive(order_key(v)?)),
            Some((v, true)) => Some(WalkCursor::Inclusive(order_key(v)?)),
        }
    }

    /// The tighter of two non-open cursors toward `direction`:
    /// - `Extremum::Min` keeps the larger lower bound (`Exclusive` beats
    ///   `Inclusive` on equal keys).
    /// - `Extremum::Max` keeps the smaller upper bound (`Exclusive` beats
    ///   `Inclusive` on equal keys).
    ///
    /// Returns `None` when the two bounds belong to different value families
    /// (e.g. `Int` vs `String`), signaling the caller to fall back to `Open`.
    pub(crate) fn tighter(self, other: Self, direction: Extremum) -> Option<Self> {
        let Some((a_val, a_inc)) = self.parts() else {
            return Some(other);
        };
        let Some((b_val, b_inc)) = other.parts() else {
            return Some(self);
        };
        let cmp = match (a_val, b_val) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::String(a), Value::String(b)) => a.cmp(b),
            _ => return None,
        };
        let prefer_other = match (direction, cmp) {
            (Extremum::Min, Ordering::Less) | (Extremum::Max, Ordering::Greater) => true,
            (Extremum::Min, Ordering::Greater) | (Extremum::Max, Ordering::Less) => false,
            (_, Ordering::Equal) => a_inc && !b_inc,
        };
        Some(if prefer_other { other } else { self })
    }
}

/// Internal cursor position or stop bound in a range index's key order.
enum WalkCursor {
    Open,
    Exclusive(OrderKey),
    Inclusive(OrderKey),
}

impl WalkCursor {
    fn step_parts(&self) -> (Option<&OrderKey>, bool) {
        match self {
            WalkCursor::Open => (None, false),
            WalkCursor::Exclusive(k) => (Some(k), false),
            WalkCursor::Inclusive(k) => (Some(k), true),
        }
    }

    fn key(&self) -> Option<&OrderKey> {
        self.step_parts().0
    }

    /// Whether `key` has not yet crossed this opposite-end stop bound when
    /// stepping in `direction`.
    fn admits_opposite(&self, key: &OrderKey, direction: Extremum) -> bool {
        let (Some(bound), inclusive) = self.step_parts() else {
            return true;
        };
        let ord = match direction {
            Extremum::Min => key.cmp(bound),
            Extremum::Max => bound.cmp(key),
        };
        match ord {
            Ordering::Less => true,
            Ordering::Equal => inclusive,
            Ordering::Greater => false,
        }
    }
}

/// A position in one range index's key order at a snapshot.
pub(crate) struct OrderedPostedWalk {
    pair: (relate_names::LabelId, relate_names::PropKeyId),
    ts: u64,
    direction: Extremum,
    /// Where the next step begins; advances to `Exclusive(key)` after each bucket.
    cursor: WalkCursor,
    /// Opposite-end bound where the walk stops (`WalkCursor::Open` for unbounded).
    stop: WalkCursor,
}

impl OrderedPostedWalk {
    pub(super) fn pair(&self) -> (relate_names::LabelId, relate_names::PropKeyId) {
        self.pair
    }
}

/// Outcome of advancing an [`OrderedPostedWalk`] to the next matching bucket.
pub(super) enum WalkOutcome<T> {
    Found(T),
    Exhausted,
    Gone,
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
    pub(crate) fn ordered_posted_pair(
        &self,
        label: &str,
        key: &str,
    ) -> Option<(relate_names::LabelId, relate_names::PropKeyId)> {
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
    #[cfg(test)]
    pub(crate) fn ordered_posted_walk_at(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
    ) -> Option<OrderedPostedWalk> {
        self.ordered_posted_walk_from(label, key, direction, ts, OrderedWalkStart::Open)
    }

    /// A walk over `(label, key)`'s declared range index starting from `start`
    /// (falling back to [`OrderedWalkStart::Open`] if `start`'s key variant
    /// does not match the index's single-variant key family).
    pub(crate) fn ordered_posted_walk_from(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        start: OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let pair = self.ordered_posted_pair(label, key)?;
        let cursor = start
            .to_cursor()
            .filter(|c| match c.key() {
                None => true,
                Some(k) => self
                    .indexes
                    .range_pairs
                    .get(&pair)
                    .is_some_and(|st| st.cursor_matches_variant(k)),
            })
            .unwrap_or(WalkCursor::Open);
        Some(OrderedPostedWalk {
            pair,
            ts,
            direction,
            cursor,
            stop: WalkCursor::Open,
        })
    }

    /// Strict bounded twin of [`Self::ordered_posted_walk_from`]: walks
    /// `[lower, upper]` from the `direction` end and stops at the opposite end.
    /// Declines (`None`) when either bound cannot convert to an [`OrderKey`],
    /// the two bounds disagree on their extremum key family, or either bound's
    /// variant does not match the index's single-variant key family.
    pub(super) fn ordered_posted_walk_in_window(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        lower: &OrderedWalkStart,
        upper: &OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let lower_cursor = lower.to_cursor()?;
        let upper_cursor = upper.to_cursor()?;
        if let (Some(lk), Some(uk)) = (lower_cursor.key(), upper_cursor.key()) {
            if !lk.same_extremum_family(uk) {
                return None;
            }
        }
        let pair = self.ordered_posted_pair(label, key)?;
        {
            let st = self.indexes.range_pairs.get(&pair)?;
            for bound in [&lower_cursor, &upper_cursor] {
                if let Some(k) = bound.key() {
                    if !st.cursor_matches_variant(k) {
                        return None;
                    }
                }
            }
        }
        let (cursor, stop) = match direction {
            Extremum::Min => (lower_cursor, upper_cursor),
            Extremum::Max => (upper_cursor, lower_cursor),
        };
        Some(OrderedPostedWalk {
            pair,
            ts,
            direction,
            cursor,
            stop,
        })
    }

    /// Advance `walk` one bucket at a time until `on_bucket` produces `Some(v)`
    /// or the walk reaches its end/opposite stop. Holds the pair's guard only
    /// to step and copy the bucket's ids, never across node reads.
    pub(super) fn advance_ordered_walk<T>(
        &self,
        walk: &mut OrderedPostedWalk,
        mut on_bucket: impl FnMut(&OrderKey, Vec<NodeId>) -> Option<T>,
    ) -> WalkOutcome<T> {
        let pairs = &self.indexes.range_pairs;
        loop {
            // The guard is held for the step only, never across node reads:
            // the key and the ids are copied out under it.
            let (key, ids): (OrderKey, Vec<NodeId>) = {
                let Some(st) = pairs.get(&walk.pair) else {
                    return WalkOutcome::Gone;
                };
                let (from, inclusive) = walk.cursor.step_parts();
                let Some((key, postings)) = st.step_from_bound(from, inclusive, walk.direction)
                else {
                    return WalkOutcome::Exhausted;
                };
                if !walk.stop.admits_opposite(key, walk.direction) {
                    return WalkOutcome::Exhausted;
                }
                (key.clone(), postings.copy_ids())
            };
            let found = on_bucket(&key, ids);
            walk.cursor = WalkCursor::Exclusive(key);
            if let Some(value) = found {
                return WalkOutcome::Found(value);
            }
        }
    }

    /// The next non-empty bucket, its live ids ascending by id — the order a
    /// stable sort over the id-ordered scan gives ties — and the walk moved
    /// past it. A bucket whose every id is stale at `ts` steps to its
    /// neighbor.
    pub(crate) fn next_ordered_bucket_at(&self, walk: &mut OrderedPostedWalk) -> WalkStep {
        let pair = walk.pair;
        let ts = walk.ts;
        match self.advance_ordered_walk(walk, |key, ids| {
            let mut live: Vec<NodeId> = ids
                .into_iter()
                .filter(|id| {
                    self.labeled_prop_at(*id, pair, ts, |v| order_key(v).as_ref() == Some(key))
                        .is_some()
                })
                .collect();
            if live.is_empty() {
                None
            } else {
                live.sort_unstable();
                Some(live)
            }
        }) {
            WalkOutcome::Found(live) => WalkStep::Bucket(live),
            WalkOutcome::Exhausted => WalkStep::Exhausted,
            WalkOutcome::Gone => WalkStep::Gone,
        }
    }
}
