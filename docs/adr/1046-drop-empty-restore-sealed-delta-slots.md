---
type: adr
area: engine
claim: 45db43464b90899db157398d97677f04d43a6c55
date: 2026-12-25
deciders: Relate maintainers
name: 1046-drop-empty-restore-sealed-delta-slots
status: accepted
tags:
  - memory
  - storage
  - perf
title: Drop empty delta slots retained by restore-sealed adjacency runs
REFERENCES:
  - "[[adr/0551-sealed-delta-adjacency-store]]"
  - "[[adr/0599-adjacency-floor-arena]]"
  - "[[adr/0608-seal-restored-adjacency]]"
  - "[[adr/0910-short-adjacency-chunks-stay-delta-at-restore]]"
  - "[[adr/1036-sealed-tombstone-side-map]]"
---

# ADR-1046: Drop empty delta slots retained by restore-sealed adjacency runs

## Context

[ADR-0608](./0608-seal-restored-adjacency.md) seals every adjacency run of at
least `RESTORE_SEAL_HOPS` hops directly into the graph-level `SealedArena`
during wholesale rebuild (restore or aborted-write rebuild). Until now,
`TypedAdj::from_runs` still installed an empty 40-byte `DeltaChunk` into the
node's delta `TypedAdj::chunks` vector for every sealed run solely so that
untyped reads could use `TypedAdj::chunks` as the single list of types in
first-seen iteration order.

[ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md) identified
two fixed per-chunk costs blocking low-degree stores from sealing short chunks
profitably:

1. Step (a), implemented by [ADR-1036](./1036-sealed-tombstone-side-map.md),
   moved the 48 B dense `TombstoneColumn` out of `ArenaStore` into a sparse
   side map.
2. Step (b) is this retained 40 B empty `DeltaChunk` slot (plus any empty
   `TypedAdj` entry in the delta `IdVec` when every run on a node is sealed),
   worth ~480 MB over 12M restore-sealed chunks.

## Decision

1. **Do not install an empty `DeltaChunk` for a restore-sealed run.**
   In `TypedAdj::from_runs` (`relate/relate-executor/src/adjacency/delta.rs`),
   when `hops.len() >= RESTORE_SEAL_HOPS && seal(type_id, &hops)` succeeds,
   skip `typed.install_chunk(DeltaChunk::empty(type_id))`. In `build_side`
   (`relate/relate-executor/src/graph/adjacency.rs`), skip inserting an empty
   `TypedAdj` into `adjacency.delta` when all runs of a node were sealed.

2. **Merge sealed-only types on read (live sealed-only types first in arena
   order, then delta chunks in first-seen order).**
   - Every adjacency reader (`AdjSide::with_adj`, `AdjReadGuards`, `HopPage`,
     `TypedAdj::for_each_hop`, `for_each_hop_with_arena`, `chunk_lens`,
     `all_chunks_len_with_arena`, `incident_rels`, and `AdjacencyCensus::of`)
     handles a node whose delta entry is absent (`&EMPTY_TYPED_ADJ`) or omits
     types that live only in `SealedArena`.
   - Untyped iteration visits live sealed-only entries (`entry.hops > 0`
     whose `type_id` is absent from `delta.chunks`) in the node's
     `SealedArena` span order, followed by `delta.chunks` in first-seen order
     (each merged with its sealed stream if folded).
     - Nodes whose runs are all restore-sealed have an empty delta and iterate
       their sealed types in exact restore first-seen order.
     - Nodes whose runs are all delta never touch the sealed arena.
     - Live-folded chunks that retain a delta slot keep their exact
       first-seen order in `delta.chunks`.
     - Post-restore WAL replay that adds a new delta type appends it after the
       restore-sealed types, matching the live writer's order.
     - Within every type, `cmp_ts_desc` hop order is unchanged.
   - Streamless tombstone-only entries (`entry.hops == 0`) with no delta chunk
     are excluded from live type iteration and chunk counts.

3. **Reclaim tombstones on sealed-only chunks during checkpoint fold.**
   - `TypedAdj::has_fold_work`, `due_chunks`, and `fold_due` also inspect
     sealed-only types on nodes that have a delta entry, folding any sealed
     chunk with a reclaimable tombstone at `horizon` without creating a delta
     slot.
   - `AdjSide::fold` also sweeps nodes present only in `SealedArena` (no
     delta entry) whose sealed chunks carry a tombstone reclaimable at
     `horizon`, reclaiming dead hops and tombstones directly in the arena
     without allocating a delta entry.

4. **Scope boundary.**
   This ADR implements step (b) of
   [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md).
   `RESTORE_SEAL_HOPS` remains at 4; any change to the restore gate is a
   separate measured decision.

## Alternatives considered

- **Keep empty delta slots and store a compact `SmallVec<[RelTypeId; 2]>` of
  type order on each node.** Rejected: still allocates per-node state in the
  delta `IdVec` for every restore-sealed node even when `SealedArena` already
  stores the node's sealed `type_id`s in restore first-seen order.
- **Store a `first_rel_id` key on every `SealedArena::Entry` to interleave
  mixed delta/sealed types in exact global first-seen order.** Rejected:
  widens `Entry` from 12 B to 20 B (+8 B on every sealed chunk, clawing back
  20% of the savings) for cross-type untyped iteration order, which openCypher
  does not specify.

## Consequences

- Every restore-sealed `(node, type)` chunk drops its 40 B `DeltaChunk` slot,
  and nodes whose runs all seal drop their delta `IdVec` entry altogether,
  reducing delta floor memory and `AdjacencyCensus::delta_bytes` on restored
  stores.
- Untyped iteration across mixed delta + sealed types visits live sealed
  types before delta-only types rather than interleaving them by original
  `first_rel_id`; within-type `cmp_ts_desc` order, all-sealed / all-delta
  orders, and post-restore WAL-replay order are preserved.
- [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md) receives
  a `Later references` note pointing here.
