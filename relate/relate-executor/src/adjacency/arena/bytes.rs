//! Byte-accounting helpers for [`SealedArena`] and [`ArenaStore`] (ADR-0599, ADR-0850).

use std::mem::size_of;

use relate_core::RelId;

use crate::memory::{id_map_heap, vec_growth, vec_heap, vec_heap_exact};

use super::{ArenaStore, Entry, SealedArena, TombstoneColumn, TombstoneStamps};

const ENTRY_STRIDE: u64 = size_of::<Entry>() as u64;
const TOMBSTONE_COLUMN_STRIDE: u64 = size_of::<TombstoneColumn>() as u64;

/// One tombstone slot's bucket stride — key, stamps and hashbrown's
/// control byte — owned beside the type, so the layout the chunk's floor
/// and growth terms price is stated once.
pub(crate) fn tombstone_bucket_stride() -> u64 {
    (size_of::<RelId>() + size_of::<TombstoneStamps>() + 1) as u64
}

/// Heap bytes for a tombstone map of `count` slots (live capacity or fresh
/// joining chunk count, ADR-0599 / ADR-0850).
pub(crate) fn tombstone_slots_heap(count: usize) -> u64 {
    id_map_heap(count, tombstone_bucket_stride())
}

/// Bytes the entry array and its lockstep tombstone column gain from `added`
/// new entries, at the length `entries` holds now.
pub(crate) fn entry_column_growth(entries: usize, added: usize) -> u64 {
    vec_growth(entries, added, ENTRY_STRIDE) + vec_growth(entries, added, TOMBSTONE_COLUMN_STRIDE)
}

/// The sealed tier's floor split (ADR-0599): the arena byte buffer, the
/// addressing structures around it, and the dead arena bytes awaiting
/// compaction. The heap census's per-side sealed terms; `arena + index` is
/// the tier's whole floor, `dead` a subset of `arena`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SealedTierBytes {
    pub arena: u64,
    pub index: u64,
    /// The dead arena ranges' share — emitted in a research-feature
    /// build only, the heap census its one reader.
    #[cfg(feature = "research")]
    pub dead: u64,
}

impl ArenaStore {
    pub(super) fn entry_column_bytes(&self) -> u64 {
        vec_heap(self.entries.len(), ENTRY_STRIDE)
            + vec_heap(self.tombstones.len(), TOMBSTONE_COLUMN_STRIDE)
    }

    /// The arena byte buffer charged at its exact encoded length (ADR-0599).
    pub(super) fn arena_bytes(&self) -> u64 {
        vec_heap_exact(self.bytes.len(), 1)
    }

    /// The entry array and the tombstone column it indexes, the tombstone
    /// column's per-entry maps included (charged at their live capacity,
    /// ADR-0850).
    pub(super) fn entry_bytes(&self) -> u64 {
        self.entry_column_bytes()
            + self
                .tombstones
                .iter()
                .map(|t| tombstone_slots_heap(t.capacity()))
                .sum::<u64>()
    }

    /// The whole tier's reserved heap minus the span table: the arena
    /// byte buffer, the entry array, and the tombstone column — the test
    /// oracle's split of [`SealedArena::tier_bytes`]; the dead bytes are
    /// the scalar [`ArenaStore::dead_bytes`], not a heap term.
    #[cfg(test)]
    pub(super) fn floor_bytes(&self) -> u64 {
        self.arena_bytes() + self.entry_bytes()
    }
}

impl SealedArena {
    /// The tier's floor split (ADR-0599) — the one composition of the
    /// tier's whole floor, which the recount's floor and the heap census
    /// both read: the arena byte buffer charged at its exact encoded
    /// length, the addressing structures around it — the entry array, the
    /// tombstone column, the span table, and the side map — and, in a
    /// research-feature build, the dead arena bytes awaiting compaction
    /// ([`ArenaStore::dead_bytes`]), the share of `arena` the next
    /// checkpoint fold reclaims.
    pub(crate) fn tier_bytes(&self) -> SealedTierBytes {
        let s = self.read();
        SealedTierBytes {
            arena: s.arena_bytes(),
            index: s.entry_bytes() + s.spans.table_bytes(),
            #[cfg(feature = "research")]
            dead: s.dead_bytes,
        }
    }
}
