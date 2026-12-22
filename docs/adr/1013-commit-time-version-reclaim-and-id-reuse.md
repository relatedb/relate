---
type: adr
area: engine
claim: fb168e94634f0d8e5e20489c3747040ca58164d2
date: 2026-12-22
deciders: Relate maintainers
name: 1013-commit-time-version-reclaim-and-id-reuse
status: accepted
tags:
  - perf
  - storage
title: Commit-time MVCC version reclamation, reclaimed ID reuse, and bounded in-memory WAL retention
REFERENCES:
  - "[[adr/0023-incremental-version-gc]]"
  - "[[adr/0529-inline-single-version-rows]]"
  - "[[adr/0532-dense-id-stores]]"
  - "[[adr/0551-sealed-delta-adjacency-store]]"
  - "[[adr/0850-sealed-tombstones-id-keyed]]"
---

# ADR-1013: Commit-time MVCC version reclamation, reclaimed ID reuse, and bounded in-memory WAL retention

## Context

Long-lived in-memory stores (`:memory:`, including `wasm32` where linear memory
never shrinks) and write-heavy workloads between checkpoints exhibited linear
memory growth under repeated committed writes to a fixed-size graph:

1. **Superseded MVCC versions and tombstones** stayed in `Chain::Spilled`
   (`nodes` and `rels`) until `Graph::gc_versions()` ran at checkpoint
   (every 10,000 commits on `:memory:`, which runs no background checkpoint
   timer). Repeated property updates on one node accumulated thousands of
   versions, and repeated delete/create replacements accumulated thousands of
   tombstoned rows and zero-hop streamless sealed adjacency entries.
2. **Monotonic IDs without reuse** ([ADR-0532](./0532-dense-id-stores.md))
   caused the dense `IdVec` slot arrays (`nodes`, `rels`, `out_adj`, `in_adj`)
   to grow linearly with every delete/create cycle even after GC reclaimed the
   dead chains, leaving permanent `None` holes in the dense arrays.
3. **In-memory WAL and dirty-mark retention.** Non-durable `MemoryVfs` WAL
   segments rotated only at `CHECKPOINT_COMMITS = 10_000` /
   `CHECKPOINT_BYTES = 64 MiB`, retaining megabytes of frames in RAM, and
   recycle-only checkpoints never cleared `Graph::dirty_nodes` /
   `Graph::dirty_rels`.

## Decision

1. **Commit-time MVCC version and streamless tombstone reclamation.**
   At the tail of `Graph::apply_redo_inner` and `Graph::commit_write`, after
   `end_write(commit_ts)` publishes the commit timestamp and any batch pin
   advances, the engine reclaims dead versions (`xmax <= gc_horizon()`) for
   the entities touched by that commit, bounded by the commit's own touched
   IDs:
   - `reclaim_unpinned_rel_deletes` ([ADR-0850](./0850-sealed-tombstones-id-keyed.md))
     also prunes dead tombstones on streamless (zero-hop, never-sealed) sealed
     adjacency entries for the deleted relationship's endpoints and charges
     the exact `SealedArena::entry_bytes` delta.
   - `reclaim_unpinned_versions` collects dead versions from touched node and
     relationship chains, folds lone live versions back to `Chain::Inline`
     ([ADR-0529](./0529-inline-single-version-rows.md)), removes emptied
     chains, prunes unused label/property index postings, and applies the
     exact incremental `used_bytes` delta without a whole-graph recount.
   - When `gc_horizon() < commit_ts` (a snapshot pin is held), the graph sets
     `has_pinned_garbage` so the next checkpoint GC cleans up deferred
     versions.
   - Optimistic conflict detection (`Graph::write_set_conflicts`) treats a
     missing (reclaimed) slot or a reused endpoint slot with no version born
     at or before `snapshot_ts` as a conflict.

2. **Reclaimed ID reuse via a lock-free-fast-path FIFO free list.**
   `Graph` holds `FreeIds` pools for reclaimed node and relationship IDs.
   An empty/below-quarantine pool costs one `Relaxed` atomic load, adding no
   mutex overhead to pure-create or bulk-load paths:
   - When a node chain empties, carries no sealed region on either side, and
     was minted at or above `checkpoint_node_floor` (protecting pre-snapshot
     IDs recorded in folder-codec sidecar key maps from aliasing before a
     subsequent checkpoint drops them; `0` on `:memory:` stores), its ID enters
     the back of `free_nodes`.
   - When a relationship chain empties, neither endpoint holds a sealed chunk
     for its relationship type (preserving [ADR-0551](./0551-sealed-delta-adjacency-store.md)'s
     no-aliasing invariant for sealed tombstones), and its ID is at or above
     `checkpoint_rel_floor`, its ID enters the back of `free_rels`.
   - Once at least `REUSE_QUARANTINE` (32) IDs are queued, `ExecGraph::create_node`
     and `ExecGraph::create_rel` pop the oldest non-live ID from the front
     before advancing the monotonic counter; uncommitted borrowed IDs are
     returned on `WriteScratch::drop` (e.g. rollback).

3. **Bounded non-durable WAL rotation and O(1) recycle-only checkpoints.**
   - Non-durable (`MemoryVfs`) WALs rotate at `MEMORY_CHECKPOINT_COMMITS = 256`
     or `MEMORY_CHECKPOINT_BYTES = 256 KiB` (durable WAL thresholds are
     unchanged).
   - Recycle-only checkpoints clear `dirty_nodes` / `dirty_rels` when no
     published snapshot exists, and skip the O(graph) `gc_versions()` walk
     when `has_pinned_garbage()` is false.

## Alternatives considered

- **Paged / sparse `IdVec` without ID reuse.** Frees empty pages of holes,
  but adds a pointer indirection on every node, relationship, and adjacency
  lookup in the hot path and still grows the outer page directory linearly.
  Rejected to preserve zero read overhead.
- **Skip WAL writes on `:memory:`.** Breaks shared-`MemoryVfs` reopen
  semantics and introduces a parallel commit path. Rejected in favor of lower
  rotation thresholds on non-durable WALs.

## Consequences

- Repeated committed property updates and node/relationship replacements on a
  fixed-size in-memory graph stay flat in logical graph bytes, dense `IdVec`
  spans, and WAL memory.
- Deleted node and relationship IDs may be reused by subsequent `CREATE`
  statements once no pinned snapshot can observe them and no sealed adjacency
  state references them; `elementId()` remains unique among all concurrently
  live entities.
- `Graph::estimate_redo_delta` continues to price the conservative pinned
  worst case; unpinned commits land at or below the estimate and maintain
  `used_bytes() == accounted_bytes()`.
