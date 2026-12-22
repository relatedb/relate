---
type: adr
area: infra
claim: fabc6674b5471a5016f653330732016bf83d707c
date: 2026-12-22
deciders: Relate maintainers
name: 1025-crash-model-out-of-order-persistence
status: accepted
tags:
  - testing
  - storage
  - wal
title: The crash model persists unsynced writes of one file out of order
REFERENCES:
  - "[[adr/0966-crash-persistence-model]]"
  - "[[adr/1011-wal-recovery-recovers-torn-segments]]"
---

# 1025: The crash model persists unsynced writes of one file out of order

## Context

The crash model ([ADR-0966](./0966-crash-persistence-model.md)) lists the
persistence kinds an image may take; its decision says narrowing or
widening that list is a new decision. One kind a real file system produces
is missing: the pages of one file written back out of order, so a later
unsynced write reaches the disk while an earlier one in the same file does
not. POSIX allows it (only `fsync` orders anything), and the follower
lane's power-off rig, which mounts the store on lazyfs, produced it: a
store reopened after a power-off with "invalid WAL payload length 0" in a
segment, a zero frame header followed by data. The open tolerates a zero
header only when the zeros run to the end of the file
([ADR-1011](./1011-wal-recovery-recovers-torn-segments.md)), and every
image the model builds either has no zero header or zeros to the end:
`ZeroFill` zeroes all unsynced bytes of a file, `Torn` keeps a prefix. The
model could not build the failing image, so it could not show the gap.

## Decision

1. **A new persistence kind, `OutOfOrder { write }`.** It is power loss
   except that the unsynced write at trace index `write` persists whole,
   every earlier unsynced write to the same file reads as zeros with its
   length kept, an earlier unsynced resize applies as it was, and every
   later unsynced operation on the file is lost. Synced content and all
   other files are as in `PowerLoss`. The image is a hole of zeros followed
   by data.
2. **Refusals.** The image is refused with a typed error when the event is
   not a pending write, when the write has no earlier pending write on its
   file (there is no hole to leave), or when the file owns no path in the
   power-loss image (the write is vacuous).
3. **Opt-in, by its own function.** The kind is enumerated by
   `out_of_order_choices(trace, at, policy)`, one choice per pending write
   that follows another pending write of a visible file. It is not a field
   of `PersistenceBound`, so every existing bound and enumeration is
   unchanged.
4. **A pinned reproduction.** A storage integration test builds the minimal
   image from a real WAL (two unsynced appends, the last write persisted,
   the earlier ones zeroed) and asserts today's refusal. When the open
   recovers the image the test fails with a message naming the defect and a
   remediation block, and becomes a regression test.
5. **The exhaustive sweep enumerates the kind once its expected-failure list
   is replaced by the empty-list design.** Enumerating it earlier would turn
   the sweep red at once on the known defect; the kind joins the sweep with
   the fix, so the sweep is green when the defect is fixed and red if it
   returns.

## Alternatives considered

- **Widen `ZeroFill` to zero a middle range.** Rejected: it would change
  the meaning of an existing kind and every test that names it; a hole
  followed by data is a different crash state, not a variant of a zero
  tail.
- **A `PersistenceBound` field.** Rejected for now: a new field breaks every
  struct literal of the bound across the crash-model tests, and the sweep
  that would read it is being rewritten.
- **Test the defect with a hand-built segment only.** Rejected: the claim is
  that a file system can produce the image, so the image comes from the
  crash model's own trace and persistence rules, as every other kind does.

## Consequences

- The crash model can build the image behind the follower lane's reopen
  failure, and the pin keeps it visible until the engine recovers it.
- The kind is a model of what a file system may do, not a measurement of
  one; like the other kinds, narrowing or widening it is a new decision.
- Nothing in the engine changes.
