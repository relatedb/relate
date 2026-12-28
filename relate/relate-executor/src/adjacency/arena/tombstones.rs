//! Sparse side map for sealed adjacency tombstones (ADR-0850, ADR-1036).
//!
//! Holds one [`TombstoneColumn`] per `(NodeId, RelTypeId)` that currently
//! carries at least one tombstone. Invariants enforced by [`TombstoneSideMap`]:
//! - A key is present if and only if its [`TombstoneColumn`] is non-empty.
//! - When the last key is removed (or on [`TombstoneSideMap::fit`] while
//!   empty), the outer map's backing allocation is released so an empty side
//!   map holds zero capacity and charges zero bytes.

use relate_core::{NodeId, RelId};
use relate_names::RelTypeId;

use crate::hash_seed::IdMap;

use super::bytes;
use super::{Entry, Tombstone};

/// A tombstone's two version stamps — the map's value half; the id it
/// answers to is the key (ADR-0850). The fold boundary's [`Tombstone`]
/// carries the id beside them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TombstoneStamps {
    pub(super) xmax: u64,
    pub(super) deleted: Option<u64>,
}

impl TombstoneStamps {
    /// Reclaimable at `horizon` (ADR-0551): the sealed position or the
    /// delta hop it hides is at or below it. The one spelling of the
    /// rule — every reclaimability probe routes here.
    pub(super) fn dead_at(&self, horizon: u64) -> bool {
        self.xmax <= horizon || self.deleted.is_some_and(|d| d <= horizon)
    }

    /// Upgrade an existing tombstone's delete stamp: a delete stamps `deleted`,
    /// while a reposition leaves an existing delete stamp untouched (ADR-0850).
    fn absorb(&mut self, deleted: Option<u64>) {
        if let Some(ts) = deleted {
            self.deleted = Some(ts);
        }
    }
}

/// One entry's tombstones, keyed by relationship id (ADR-0850): the
/// delete path's dedupe, the price path's freshness probe and the read
/// path's filter are one lookup each, never a scan of the entry's history.
pub(crate) type TombstoneColumn = IdMap<RelId, TombstoneStamps>;

/// Whether any tombstone in `column` is reclaimable at `horizon`.
pub(super) fn any_dead_at(column: &TombstoneColumn, horizon: u64) -> bool {
    column.values().any(|t| t.dead_at(horizon))
}

/// Whether `id` is visible at snapshot `ts` given its chunk's optional
/// tombstone column — the one spelling of the visibility predicate across
/// materializing and streaming arena reads.
#[inline]
pub(super) fn hop_visible(column: Option<&TombstoneColumn>, id: RelId, ts: u64) -> bool {
    column.is_none_or(|col| col.get(&id).is_none_or(|t| t.xmax > ts))
}

/// The one "the fold's streamless reclaim would modify this entry" rule,
/// read by the sweep's candidate walk and by the reclaim itself.
pub(super) fn streamless_reclaimable(entry: Entry, column: &TombstoneColumn, horizon: u64) -> bool {
    !entry.has_stream() && any_dead_at(column, horizon)
}

/// Sparse `(NodeId, RelTypeId) -> TombstoneColumn` side map (ADR-1036).
#[derive(Default)]
pub(super) struct TombstoneSideMap(IdMap<(NodeId, RelTypeId), TombstoneColumn>);

impl TombstoneSideMap {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Look up `(node, type_id)`'s tombstone column with an `is_empty()` fast
    /// path so tombstone-free arenas skip hashing entirely.
    #[inline]
    pub(super) fn get(&self, node: NodeId, type_id: RelTypeId) -> Option<&TombstoneColumn> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&(node, type_id))
    }

    /// Replace `(node, type_id)`'s tombstones, removing the key if `tombstones`
    /// is empty.
    pub(super) fn set(&mut self, node: NodeId, type_id: RelTypeId, tombstones: Vec<Tombstone>) {
        if tombstones.is_empty() {
            self.remove(node, type_id);
            return;
        }
        let column: TombstoneColumn = tombstones
            .into_iter()
            .map(|t| {
                (
                    t.id,
                    TombstoneStamps {
                        xmax: t.xmax,
                        deleted: t.deleted,
                    },
                )
            })
            .collect();
        self.0.insert((node, type_id), column);
    }

    /// Record a tombstone for `id` on `(node, type_id)`, upgrading an existing
    /// reposition stamp when `deleted` is `Some`.
    pub(super) fn record(
        &mut self,
        node: NodeId,
        type_id: RelTypeId,
        id: RelId,
        ts: u64,
        deleted: Option<u64>,
    ) {
        self.0
            .entry((node, type_id))
            .or_default()
            .entry(id)
            .or_insert(TombstoneStamps { xmax: ts, deleted })
            .absorb(deleted);
    }

    /// Remove `(node, type_id)`, releasing the outer map's backing table when
    /// the last key disappears.
    pub(super) fn remove(&mut self, node: NodeId, type_id: RelTypeId) {
        if self.0.is_empty() {
            return;
        }
        self.0.remove(&(node, type_id));
        if self.0.is_empty() {
            self.0 = IdMap::default();
        }
    }

    /// Retain live tombstones on a streamless entry in a single mutable lookup.
    /// Returns `Some(freed_inner_bytes)` if the entry's column became empty
    /// (and should be removed together with its `Entry`), or `None` otherwise.
    pub(super) fn reclaim_streamless_column(
        &mut self,
        node: NodeId,
        entry: Entry,
        horizon: u64,
    ) -> Option<i64> {
        let col = self.0.get_mut(&(node, entry.type_id))?;
        if !streamless_reclaimable(entry, col, horizon) {
            return None;
        }
        let tb_before = bytes::tombstone_slots_heap(col.capacity()) as i64;
        // `HashMap::retain` preserves `capacity()`, so only dropping an
        // emptied entry's map moves the inner tombstone capacity term.
        col.retain(|_, t| !t.dead_at(horizon));
        col.is_empty().then_some(tb_before)
    }

    /// Total heap bytes of the outer side map plus every present inner column.
    pub(super) fn heap_bytes(&self) -> u64 {
        bytes::tombstone_side_map_heap(self.0.capacity())
            + self
                .0
                .values()
                .map(|t| bytes::tombstone_slots_heap(t.capacity()))
                .sum::<u64>()
    }

    /// Release the outer table when empty, or shrink it tight when non-empty.
    pub(super) fn fit(&mut self) {
        if self.0.is_empty() {
            self.0 = IdMap::default();
        } else {
            self.0.shrink_to_fit();
        }
    }

    /// Assert the outer side map and every present inner column sit on valid
    /// ladder rungs, with zero capacity when empty and no empty inner columns.
    /// Returns the number of tombstoned entries.
    #[cfg(test)]
    pub(super) fn assert_fit(&self) -> usize {
        if self.0.is_empty() {
            assert_eq!(
                self.0.capacity(),
                0,
                "an empty tombstone side map allocates nothing"
            );
        } else {
            assert!(self.0.capacity() >= self.0.len());
            assert_eq!(
                self.0.capacity(),
                crate::memory::id_map_capacity(self.0.capacity()),
                "the tombstone side map sits on a ladder rung (len {}, cap {})",
                self.0.len(),
                self.0.capacity()
            );
        }
        for t in self.0.values() {
            assert!(!t.is_empty(), "empty tombstone columns are removed");
            assert!(t.capacity() >= t.len());
            assert_eq!(
                t.capacity(),
                crate::memory::id_map_capacity(t.capacity()),
                "a tombstone map sits on a ladder rung (len {}, cap {})",
                t.len(),
                t.capacity()
            );
        }
        self.0.len()
    }
}
