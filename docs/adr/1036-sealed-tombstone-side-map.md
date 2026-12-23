---
type: adr
area: engine
claim: a66c12bd4b5d2cce59d4cf48fbb9df6cc6859d1d
date: 2026-12-23
deciders: Relate maintainers
name: 1036-sealed-tombstone-side-map
status: accepted
tags:
  - memory
  - storage
  - perf
title: Hold sealed adjacency tombstone columns in a sparse side map
REFERENCES:
  - "[[adr/0355-fxhash-core-maps-and-interned-domain-reads]]"
  - "[[adr/0551-sealed-delta-adjacency-store]]"
  - "[[adr/0599-adjacency-floor-arena]]"
  - "[[adr/0850-sealed-tombstones-id-keyed]]"
  - "[[adr/0910-short-adjacency-chunks-stay-delta-at-restore]]"
---

# ADR-1036: Hold sealed adjacency tombstone columns in a sparse side map

## Context

[ADR-0599](./0599-adjacency-floor-arena.md) placed the sealed adjacency
tier's fixed headers in a flat `entries: Vec<Entry>` (12 B per
`(node, type)` chunk) with a parallel lockstep `tombstones: Vec<TombstoneColumn>`
column so `Entry` stayed 12 B. [ADR-0850](./0850-sealed-tombstones-id-keyed.md)
changed `TombstoneColumn` from `Vec<Tombstone>` (24 B inline header) to
`IdMap<RelId, TombstoneStamps>` (48 B inline header) to eliminate
quadratic deletion scans.

Because `tombstones` is a dense vector with one slot per sealed entry,
every sealed `(node, type)` chunk pays a 48 B inline `IdMap` header
(plus `Vec` capacity reservation slack) even when it has never held a
tombstone. On a freshly restored or read-mostly store, **100% of sealed
chunks have zero tombstones**. [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md)
measured the sealed tier's per-chunk fixed cost at ~64 B (12 B `Entry` +
span-table share + 48 B empty `TombstoneColumn`), making the dense
tombstone column three quarters of the fixed overhead and blocking
low-degree stores from sealing short chunks profitably.

## Decision

1. **Replace the dense lockstep column with a sparse side map keyed by
   `(NodeId, RelTypeId)`.**
   In `ArenaStore` (`relate/relate-executor/src/adjacency/arena.rs`),
   replace `tombstones: Vec<TombstoneColumn>` with
   `tombstones: IdMap<(NodeId, RelTypeId), TombstoneColumn>` (Fx-hashed,
   [ADR-0355](./0355-fxhash-core-maps-and-interned-domain-reads.md)).
   A `(node, type_id)` entry exists in `tombstones` if and only if its
   `TombstoneColumn` is non-empty.

2. **Zero-cost fast path for tombstone-free arenas and restores.**
   - Wholesale restore (`SealedArena::install`) allocates no tombstone
     storage at all; `tombstones` stays empty (0 heap bytes).
   - Read paths (`visible_hops`, tombstone probes, streamless-reclaim
     walks) check `self.tombstones.is_empty()` first and skip hashing
     entirely when no tombstones exist in the arena; otherwise they look
     up `&(node, type_id)`.
   - `tombstone_deleted` inserts a `(node, type_id)` entry on demand.
   - `put_chunk`, `reclaim_streamless_tombstones`, and entry removal
     remove the `(node, type_id)` key whenever its `TombstoneColumn`
     empties, so empty inner maps never linger in the side map.
   - `entries` shifts (inserts, removals, and arena compactions) no
     longer touch or shift tombstone slots, because `(NodeId, RelTypeId)`
     is invariant across entry-index movement.

3. **Exact memory accounting and admission pricing.**
   In `relate/relate-executor/src/adjacency/arena/bytes.rs` and
   `relate/relate-executor/src/graph/accounting/adjacency.rs`:
   - Drop `TOMBSTONE_COLUMN_STRIDE` (48 B) from `entry_column_bytes()`
     and `entry_column_growth()`: adding a sealed entry charges only the
     12 B `Entry` vector growth.
   - Charge the side map's outer hashbrown table at its live capacity via
     `id_map_heap(self.tombstones.capacity(), tombstone_side_map_bucket_stride())`
     (where the bucket stride is
     `size_of::<(NodeId, RelTypeId)>() + size_of::<TombstoneColumn>() + 1`),
     plus the sum of inner `tombstone_slots_heap(col.capacity())` across
     present entries.
   - In `Graph::price_sealed_event` and fold pricing, charge outer
     side-map growth (`id_map_growth`) only when a chunk transitions from
     absent (0 tombstones) to present (≥ 1 tombstones), alongside the
     inner column's slot growth. `used_bytes` stays exact against the
     recount oracle.

4. **Scope boundary.**
   This ADR covers step (a) of
   [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md)
   only. `RESTORE_SEAL_HOPS` stays at 4 until step (b) (dropping the
   retained 40 B empty delta slot for restore-sealed runs) is decided and
   measured separately.

## Alternatives considered

- **Key the side map by `entries` index (`usize` / `u32`).** Rejected:
  `ArenaStore::insert_entry` and `remove_entry` shift entry indices for
  every subsequent span, which would force re-keying the side map on
  every entry insert, removal, or compaction. `(NodeId, RelTypeId)` is
  already in hand at every caller and never moves when `entries` shifts.
- **Keep `Vec<Option<Box<TombstoneColumn>>>` as a dense column.**
  Rejected: still pays 8 B per sealed chunk (~96 MB at 12M chunks) plus
  a separate heap allocation per tombstoned chunk, whereas a sparse side
  map pays 0 B for tombstone-free chunks.
- **Pack tombstones into a flat arena sorted by `(NodeId, RelTypeId)`.**
  Rejected: loses O(1) delete-path insertion ([ADR-0850](./0850-sealed-tombstones-id-keyed.md))
  on churn-heavy nodes.

## Consequences

- Per-chunk sealed fixed cost drops by 48 B (+ `Vec` slack) for every
  tombstone-free chunk — from ~64 B to ~16 B (12 B `Entry` + span-table
  share) — eliminating the dominant fixed-cost term identified in
  [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md).
- Chunks that hold active tombstones pay one outer map bucket (~65 B
  amortized at load factor) in addition to the inner `IdMap` slots,
  which is bounded by the live tombstoned chunk count and reclaimed when
  tombstones empty at fold or commit-time reclaim.
- Read-heavy and freshly restored stores take a single `is_empty()`
  check on the side map; delete-heavy chunks keep O(1) lookup and dedupe
  from [ADR-0850](./0850-sealed-tombstones-id-keyed.md).
- When accepted and implemented, [ADR-0850](./0850-sealed-tombstones-id-keyed.md)
  and [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md)
  receive `Later references` notes pointing here.
