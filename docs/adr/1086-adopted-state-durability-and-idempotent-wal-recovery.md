---
type: adr
area: engine
claim: 149cb6a7e63a3385cdf9a26bb599eb958d264ba6
date: 2026-12-30
deciders: Relate maintainers
name: 1086-adopted-state-durability-and-idempotent-wal-recovery
status: accepted
tags:
  - storage
  - wal
  - durability
  - checkpoint
title: Adopted-state durability barriers, idempotent WAL recovery, and non-poisoning recycle
REFERENCES:
  - "[[adr/0077-embedded-durability-boundary]]"
  - "[[adr/0089-immutable-checkpoint-shard-publication]]"
  - "[[adr/0114-wal-recovery-rejects-undecodable-records]]"
  - "[[adr/0137-wal-follow]]"
  - "[[adr/0643-checkpoint-cuts-before-the-dump]]"
  - "[[adr/0933-schema-mirror-temp-leftover]]"
  - "[[adr/0966-crash-persistence-model]]"
  - "[[adr/1011-wal-recovery-recovers-torn-segments]]"
---

# 1086: Adopted-state durability barriers, idempotent WAL recovery, and non-poisoning recycle

## Context

The recorded-trace crash models and WAL state-machine tests
([ADR-0966](./0966-crash-persistence-model.md)) exposed four related
durability and recovery contract gaps across `relate-storage` and the
checkpoint path:

1. **Adopted snapshot manifests treated as durable.** A process killed
   between renaming `manifest.json` and syncing the store root directory
   leaves a manifest entry that is visible to the next process but not
   durable across a later power cut. When the next writable open removes
   old Parquet parts during orphan sweep or a later checkpoint publishes
   new parts into `nodes/` or `relationships/` (syncing those
   subdirectories), a power cut that drops the unsynced manifest rename
   leaves either an older manifest naming a deleted part or shard objects
   without a manifest.
2. **WAL open repairs racing ahead of closed-segment barriers, leaking
   temporaries, and losing layout idempotency.**
   - Open-time WAL repairs (`repair_magic`, `replace_torn_tail`, and
     creating a replacement active segment) sync the WAL directory and
     make later segments reachable without first barriering earlier
     unsynced closed segments (e.g. from a relaxed rotation), allowing a
     later frame to survive above a lost earlier frame. In addition,
     `scan_segments` and replay did not stop at an LSN hole above
     `checkpoint_lsn`, allowing out-of-order unsynced writeback across a
     relaxed rotation to recover a non-prefix state.
   - Rewriting a torn segment through an atomic temporary file
     (`<segment>.log.tmp-<hex>`) left stale temporary files behind when a
     kill landed inside the repair, with no later open sweeping them.
   - Trimming a torn active segment before creating its replacement active
     segment erased the torn-tail evidence mid-repair: a kill between the
     two steps left one segment where a clean open of the same disk
     produced two.
   - Rotating away from a trimmed active segment with zero uncheckpointed
     commits skipped recording the trimmed segment in `source.closed`, so
     later `recycle` calls never removed it.
3. **Follower walk assumptions over leftover segments.** When an older
   segment remained on disk below the checkpoint, `Wal::open_readonly`
   could anchor the follow cursor below `checkpoint_lsn` (causing the
   first `Idle` to regress `wal.lsn`), `follow_walk` could return `Idle`
   when `from_lsn < checkpoint_lsn` with no bridging WAL records, and
   restarting a walk from offset `0` compared pre-cursor historical frames
   against the follower's post-cursor `commit_ts`.
4. **WAL poisoning on non-ambiguous failures.** `Wal::recycle` poisoned
   the active WAL handle on a failed `remove_file` of an obsolete closed
   segment, and `swap_to_fresh_segment` poisoned the handle even when
   `open(create_truncate)` failed before creating any file on disk. In
   `EverySecond` mode, `rotate_for_mode` also issued a barrier inside
   background checkpoint rotation that could poison the live WAL on a
   transient fault even though [ADR-0643](./0643-checkpoint-cuts-before-the-dump.md)
   isolates checkpoint failures from live writers.

## Decision

Establish four unified recovery and durability invariants:

1. **Adopted manifest durability barrier (snapshot twin of ADR-1011).**
   On a durable VFS, a writable Parquet open syncs the store root
   directory (`sync_dir("")`) when adopting an existing `manifest.json`
   before `sweep_orphans` deletes any unreferenced object, and
   `AnchorState::ensure` syncs the store root directory before publishing
   the first shard or ontology object of a generation whenever a previous
   manifest exists. Read-only opens never sync directories.
2. **Pure WAL scan, barriered open repairs, crash-idempotent trim order,
   temp sweep, and contiguous prefix recovery.**
   - `scan_segments` is read-only: unwritten active-segment magic repair
     is deferred to the writable open.
   - After validation succeeds, a writable WAL open performs a best-effort
     sweep of stale `<segment>.log.tmp-*` files under the WAL prefix
     (mirroring [ADR-0933](./0933-schema-mirror-temp-leftover.md)).
   - Before issuing any directory-syncing open repair (`repair_magic`,
     `replace_torn_tail`, or creating a replacement active segment), the
     writable open barriers every earlier framed closed segment
     (`WalSource::barrier_closed`).
   - `scan_segments` and `for_each_after` enforce strict LSN contiguity
     starting at `checkpoint_lsn + 1`; any frame above an LSN hole stops
     the scan as a closed-tolerated tail so recovery always lands on a
     valid prefix.
   - When the active segment carries a closed-tolerated torn tail
     (incomplete frame or all-zero tail to EOF), writable open creates and
     syncs the replacement active segment `current_id + 1` *before*
     trimming `current_id` (removing the empty replacement only on a live
     transient I/O error), so every kill point inside the open converges
     to the same two-segment layout. Active-only tails (bad CRC or
     non-zero bytes behind an all-zero header) still trim before creating
     `current_id + 1` so closed-segment bitrot refusal is preserved.
   - Every trimmed active segment is recorded in `source.closed` with its
     scanned high-water mark (or `None` when frameless) and un-barriered
     bytes standing so later `recycle` drops it and later barriers still
     issue `durability_barrier` on the replaced inode.
3. **Monotonic, gap-aware follower walk.**
   - `Wal::open_readonly` never anchors `follow_cursor` below
     `checkpoint_lsn`.
   - `walk_follow_segments` returns `FollowOutcome::Gap` instead of `Idle`
     whenever no bridging records exist and `from_lsn < checkpoint_lsn`.
   - Restarting a follow walk from offset `0` checks within-segment
     monotonicity from `scan_ts = 0` and checks `commit_ts` advancement
     against `cursor.commit_ts` only on delivered frames (`lsn > from_lsn`).
4. **Poison only on genuinely uncertain WAL state.**
   - `Wal::recycle` removes obsolete closed segments one by one, drops
     each segment from `source.closed` only after `remove_file` succeeds,
     and propagates any removal error without poisoning the active WAL.
   - `swap_to_fresh_segment` separates `open(create_truncate)` from
     writing/syncing the magic so a failed create that touched nothing on
     disk does not poison the active handle.
   - `EverySecond` uses relaxed rotation for checkpoints (matching
     `Snapshot`), while `Wal::needs_sync` also reports unsynced framed
     closed segments so the periodic durability worker barriers them in
     segment order.

## Consequences

- Every crash point inside Parquet checkpoint publication and WAL open
  recovery converges to a valid, openable prefix with no stray temporary
  files and no layout divergence across killed opens.
- Read-only opens remain strictly non-mutating (no directory syncs, no
  temp sweeps, no repairs).
- Background checkpoint rotation or recycle faults no longer poison a
  healthy live writer handle.
- All previously pinned durability defect permissions in the storage and
  database crash models and the WAL follower state-machine suite are
  retired.
