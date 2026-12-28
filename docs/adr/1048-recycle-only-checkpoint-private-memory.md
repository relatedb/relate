---
type: adr
area: engine
claim: 6d9920fd7fdbf4484f993ea131a0abc8366b8b52
date: 2026-12-25
deciders: Relate maintainers
name: 1048-recycle-only-checkpoint-private-memory
status: accepted
tags:
  - checkpoint
  - durability
  - memory
title: Recycle-only checkpoints apply to a private `:memory:` store, not to a caller-supplied VFS
REFERENCES:
  - "[[adr/0041-timed-checkpoint]]"
  - "[[adr/0105-optional-parquet-codec]]"
---

# ADR-1048: Recycle-only checkpoints apply to a private `:memory:` store, not to a caller-supplied VFS

## Context

[ADR-0105](./0105-optional-parquet-codec.md) lets an automatic checkpoint of
a store whose snapshot VFS is not durable skip the snapshot dump and only
recycle the WAL up to the checkpoint LSN. Its premise is `:memory:`: the
engine builds a private `MemoryVfs`, nothing ever reads the snapshot back,
and the next open creates a new one, so a dump into RAM is pure cost.

The skip is keyed on the VFS reporting `durable() == false`, not on the
premise. `Database::open_vfs` also runs a store on a caller-supplied
`MemoryVfs`, and the caller can reopen that same VFS. There the recycled
segments are the only copy of an acknowledged row: a killed commit or
checkpoint, a second commit and a plain reopen lose the row the first
commit acknowledged. The database-level crash model found this.

## Decision

1. **Recycle-only applies to a private `:memory:` store only.** An
   automatic checkpoint skips the dump when the engine built the store's
   `MemoryVfs` itself and holds the only handle to it. The store records
   this once at construction (`StoreTarget::is_private_memory`); only the
   `:memory:` constructors set it.
2. **Every other store dumps before it recycles**, whether or not its VFS
   reports `durable()`. A caller-supplied VFS is reopenable, so a reopen
   after any checkpoint recovers every acknowledged commit, the same
   contract as a store on disk.
3. **Explicit checkpoints are unchanged**: they always dump
   ([ADR-0041](./0041-timed-checkpoint.md)).
4. **Rotation bounds follow the same fact.** Only a private `:memory:` store
   rotates at the small memory bounds (256 commits or 256 KiB), because only
   its rotation is an O(1) recycle. Every other store, including a
   caller-supplied non-durable VFS, rotates at the durable bounds (10 000
   commits or 64 MiB), so a dump does not run every 256 commits.

## Alternatives considered

- **Dump on every `MemoryVfs`, no recycle-only path.** One rule and no
  ownership condition, but private `:memory:` stores would write a RAM
  snapshot on every WAL rotation and on close, the cost
  [ADR-0105](./0105-optional-parquet-codec.md) removed. Rejected for the
  write-path performance cost.
- **Keep the rule and document the loss.** A reopen of a caller-supplied
  non-durable VFS may drop acknowledged rows. Rejected: it is a silent
  loss behind an ordinary API.

## Consequences

- A store on a caller-supplied non-durable VFS pays a RAM snapshot on WAL
  rotation (every 10 000 commits or 64 MiB) and on close. Private
  `:memory:` stores keep their current cost.
- The recycle-only branch gains one condition, read from a flag fixed at
  construction, so there is no second source of truth for "reopenable".
- The database-level crash model's non-durable-VFS expected failure is
  retired; its witnesses join the retired-defect regression test.
