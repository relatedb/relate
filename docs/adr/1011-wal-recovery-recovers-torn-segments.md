---
type: adr
area: engine
claim: 5fd09cbfcecd711267b1ec120a71ef5eeefb3146
date: 2026-12-22
deciders: Relate maintainers
name: 1011-wal-recovery-recovers-torn-segments
status: accepted
tags:
  - storage
  - wal
title: WAL recovery recovers torn segment headers and zero-filled tails
REFERENCES:
  - "[[adr/0077-embedded-durability-boundary]]"
  - "[[adr/0086-bounded-persistence-input]]"
  - "[[adr/0114-wal-recovery-rejects-undecodable-records]]"
  - "[[adr/0966-crash-persistence-model]]"
---

# 1011: WAL recovery recovers torn segment headers and zero-filled tails

## Context

The recorded-trace crash model
([ADR-0966](./0966-crash-persistence-model.md)) found three crash images
that failed the open while the store's durable prefix was intact:

1. **A zero-filled tail.** A file system can extend a file's length before
   its data reaches stable storage; a power loss between leaves a WAL
   segment whose length covers the unsynced extension but whose bytes past
   the last durable frame read as zeros. The scanner read the zero run at
   the frame boundary as a frame header with payload length 0, a
   structurally invalid frame, and failed the open with
   `invalid WAL payload length 0`.
2. **A torn-short highest segment.** A crash between a segment's create and
   its magic write — during store creation, a killed rotation, or after a
   restart adopted a segment whose magic was never synced — leaves the
   highest segment holding fewer than the 8 magic bytes. The open failed
   with `truncated WAL magic`. Fewer than 8 bytes can hold no frame, so no
   commit can exist in such a file.
3. **A torn-empty closed segment.** Two relaxed rotations (which skip the
   durability barrier and the new segment's magic sync) plus power loss can
   leave a closed segment whose directory entry persisted but whose contents
   never did: an empty (or proper-magic-prefix) file below the highest
   segment. The open refused it with `truncated WAL magic`.

In all three the zeros or the missing bytes were never written by any
writer: the durable prefix ends at the last complete frame, and refusing
the open bricks a store whose durable contents are intact, contradicting
INV-DUR-1's requirement that recovery be a function of the durable WAL
prefix.

[ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md) fixes the
tolerated torn tail as two cases: an incomplete frame at end of file on
any segment, and a complete final frame failing its checksum at the
active segment's end of file. A zero-filled tail is neither: the header
is complete (eight readable bytes) and no checksum is evaluated, because
the length field is invalid first. The two torn-short-header cases involve
no frame bytes at all.

## Decision

### 1. A zero run to end of file is a torn tail

A run of zero bytes from a frame boundary to the physical end of a WAL
segment is the third tolerated torn-tail case, beside
[ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md)'s two.
Recovery treats the run as never written: it replays the durable prefix,
and a writable open trims the zeros with the existing torn-tail
replacement ([ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md)'s
mechanism — the trim is applied only after every segment has scanned
without error, so a hard failure still leaves all WAL bytes untouched).

The tolerance holds on any segment, closed or active: a relaxed rotation
skips the durability barrier, so the same unwritten-extension artifact can
sit on a just-closed segment exactly as an incomplete frame can, and the
existing incomplete-frame tolerance already applies on any segment. Under
the trusted base INV-DUR-1 states (a file sync persists content; the frame
CRC detects torn and corrupt frames), synced bytes never read back as
zeros, so tolerating the run on a barriered closed segment weakens no
full-mode guarantee: such an image is outside the trusted base, not a lost
acknowledged commit.

INV-DUR-1's statement in
[`docs/verification/invariants.md`](../verification/invariants.md) names
the third case: the torn tail is an incomplete frame at end of file, a
run of zero bytes from a frame boundary to end of file, or a complete
final frame failing its checksum at the active segment's end of file.

### 2. A torn-short highest segment is recovered when the shape is proven

A highest segment shorter than the magic — empty, or a proper prefix of
the magic — holds no frame. It is interpreted as a torn creation or
rotation artifact, and the open recovers: a writable open completes the
magic through an atomic replacement, and a read-only open treats the
segment as frameless. The interpretation is admitted only when one of
three facts proves the shape:

- a clean predecessor (a torn rotate),
- the first-segment id (a torn store creation), or
- a published checkpoint (a sole non-first segment whose predecessors were
  recycled after publication, or whose relaxed entries were lost).

A sole short non-first segment with no covering checkpoint is refused
with a typed error naming the segment: without a manifest it means
directory damage outside the crash model, and opening as a fresh store
would present an empty store where data may have existed.

### 3. A torn-short closed segment is skipped as frameless

A closed segment shorter than the magic — empty, or a proper prefix of
the magic — is a torn relaxed rotation and holds no frame. The
closed-segment inventory carries a typed high-water mark,
`ClosedSegment.high: Option<SegmentHigh>`: `None` means the segment
delivered no frames, and one predicate ("this segment delivered frames")
defines the state in both producers — the scan and the live rotation. The
open scan, the replay walk, `records_after` pagination, and the live
follower all skip a frameless segment; recycling treats it as covered; and
the checkpoint pin names the latest framed closed segment, or the WAL tip
when no closed segment delivered frames — never a frameless row's
placeholder below every LSN the WAL holds.

### What stays a hard error

- Short content that is not empty or a proper magic prefix, anywhere — a
  created file or a magic write never produces other bytes.
- A zero-length header followed by any non-zero byte, or a zero-length
  header with a non-zero checksum field: something wrote there, so the
  file is corruption, not an unwritten extension.
- A checksum failure in a closed segment, and a checksum-valid frame
  whose payload does not decode ([ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md),
  unchanged).
- A sole short non-first segment with no covering checkpoint.

## Alternatives considered

- **Keep refusing the open on each image.** Rejected: each bricks a store
  whose durable prefix is intact, on images mainstream file systems and
  the crash model produce after power loss.
- **Tolerate a length-0 header without the zero-run check.** Rejected: a
  length-0 header followed by non-zero bytes is not an unwritten
  extension; failing closed keeps real corruption visible.
- **Tolerate a zero-filled tail only on the active segment.** Rejected:
  inconsistent with the incomplete-frame tolerance, and it leaves the
  relaxed-rotation form of the same artifact bricking opens.
- **Treat any sole short segment as a fresh store.** Rejected: a sole
  short non-first segment without a covering checkpoint is directory
  damage outside the crash model; presenting it as an empty store would
  silently drop data the store may have held. The checkpoint-coverage
  condition admits every legitimate case the crash model produces.
- **Encode "holds no frames" as a zero-valued row** (`max_lsn: 0,
  commit_ts: 0`). Rejected: an in-band sentinel on a field whose domain
  starts at 1; a frameless row published as the checkpoint pin would name
  LSN 0 below every commit. The typed `Option<SegmentHigh>` carries the
  absence, and the pin walks to the latest framed row.

## Consequences

- A store whose WAL segment carries a zero-filled unsynced tail, whose
  highest segment is torn short, or whose closed segment lost its
  unbarriered header opens and recovers its durable prefix instead of
  failing.
- The three crash-model findings and the sampled-tier finding of the same
  torn-short-closed shape leave their expected-defects lists; both lists
  may only shrink, so the cases cannot regress silently.
- [ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md) gains a
  Later references note naming this ADR; its tolerated cases and its
  undecodable-record rule are unchanged.
- `docs/verification/invariants.md` (INV-DUR-1) names the zero-filled
  tail as the third tolerated-tail case.

## Later references

- [ADR-1028](./1028-wal-recovery-tolerates-out-of-order-zero-header.md)
  drops the `tail_is_zero` suffix check so an all-zero 8-byte frame
  header (`[0u8; 8]`) followed by out-of-order unsynced bytes is also
  recovered as a torn tail; a zero-length header with a non-zero
  checksum field remains a hard error.
- [ADR-1086](./1086-adopted-state-durability-and-idempotent-wal-recovery.md)
  extends adopted-state barriers to snapshot manifests and open-time WAL
  repairs, enforces LSN contiguity above `checkpoint_lsn`, makes
  torn-tail open recovery crash-idempotent with stale temporary-file
  sweeping, hardens the follower walk, and keeps obsolete-segment
  recycling non-poisoning.
