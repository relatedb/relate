---
type: adr
area: storage
claim: cbda3f11ae6c33bd4bf2250a6448cb4aac7c8610
date: 2026-12-23
deciders: Relate maintainers
name: 1028-wal-recovery-tolerates-out-of-order-zero-header
status: accepted
tags:
  - storage
  - wal
  - durability
  - recovery
title: WAL recovery tolerates an all-zero frame header followed by unsynced data
REFERENCES:
  - "[[adr/0114-wal-recovery-rejects-undecodable-records]]"
  - "[[adr/1011-wal-recovery-recovers-torn-segments]]"
  - "[[adr/1025-crash-model-out-of-order-persistence]]"
---

# 1028: WAL recovery tolerates an all-zero frame header followed by unsynced data

## Context

[ADR-1011](./1011-wal-recovery-recovers-torn-segments.md) widened WAL
recovery to treat a zero-length frame header (`[0u8; 8]`) as a torn tail
only when every remaining byte to end of file is zero (`tail_is_zero`).
That rule assumed a filesystem only zero-fills a contiguous suffix past
the durable prefix.

POSIX does not order unsynced page writeback within a file until `fsync`.
A filesystem can flush a later unsynced page while leaving an earlier
unsynced page zero-filled — the `Persistence::OutOfOrder` crash shape
modeled in [ADR-1025](./1025-crash-model-out-of-order-persistence.md) and
reproduced under power-off testing on lazyfs. When two unsynced appends
land out of order (or a single unsynced frame straddles a page boundary
whose header page is lost while its payload page lands), the segment
carries an all-zero 8-byte frame header (`crc == 0, len == 0`) at a frame
boundary followed by non-zero bytes. Because `tail_is_zero` rejects any
non-zero byte after the header, `Wal::open` refused the store with
`invalid WAL payload length 0` instead of recovering the durable prefix.

## Decision

1. **On the active WAL segment, an all-zero 8-byte frame header (`[0u8; 8]`)
   at a frame boundary is a tolerated torn tail, regardless of the bytes that
   follow it.** `scan_seg` yields `tail_at = Some(frame_start)` and stops
   scanning the segment without requiring trailing zeros to EOF. On writable
   open, `replace_torn_tail` trims the segment at `frame_start`; on read-only
   open and follower walks, the scan delivers the valid prefix and leaves the
   file untouched. On a closed segment, `[0u8; 8]` remains tolerated only when
   zeros run to EOF (`tail_is_zero`, [ADR-1011](./1011-wal-recovery-recovers-torn-segments.md)),
   so non-zero bytes behind a zeroed header in a synced closed segment stay a
   hard corruption error.
2. **On the active WAL segment, an all-zero segment header (`SegmentHeader::Zeroed`:
   `1..8` zero bytes or `[0u8; 8]` at offset 0) is treated as a torn segment
   header.** When a relaxed rotation (`rotate_relaxed`) writes a new segment's
   magic without syncing and a subsequent unsynced append to that segment lands
   out of order, the segment is longer than 8 bytes with `[0u8; 8]` at offset
   0. `classify_segment_header` models segment headers explicitly
   (`Whole`, `ShortPrefix`, `Zeroed`, `Invalid`): on an
   interpretable active segment, writable open atomically replaces `ShortPrefix`
   or `Zeroed` with a clean `MDBWAL03` magic and read-only/follower walks skip
   it as frameless; a sole non-first segment without a covering checkpoint stays
   refused. On a closed interior segment, `Zeroed` falls through to `scan_seg`
   and stays a hard `invalid WAL magic` error, preventing silent log holes.
3. **A zero-length frame header with a non-zero checksum field (`len == 0
   && crc != 0`) remains a hard error.** Relate never writes a zero-length
   frame, so non-zero bytes in the checksum field beside a zero length
   prove corruption rather than an unwritten zero page.
4. **Closed-segment checksum failures and undecodable frames stay hard
   errors.** The corruption boundaries in
   [ADR-0114](./0114-wal-recovery-rejects-undecodable-records.md) and
   [ADR-1011](./1011-wal-recovery-recovers-torn-segments.md) are
   otherwise unchanged: a synced frame's non-zero header cannot become
   `[0u8; 8]` from a single-field corruption, and a checksum-valid frame
   whose payload fails to decode still fails the open everywhere.
5. **Crash-model integration.** Per
   [ADR-1025](./1025-crash-model-out-of-order-persistence.md) §4–§5, the
   pinned reproduction test becomes a regression test asserting prefix
   recovery, and `out_of_order_choices` joins the exhaustive crash sweep.

## Alternatives considered

- **Keep `tail_is_zero` and tolerate non-zero bytes only after a full
  zeroed frame or page-aligned gap.** Rejected: an unsynced frame whose
  8-byte header lands at the end of an unflushed page and whose payload
  starts on the next flushed page puts a non-zero payload byte
  immediately at offset `+8` after `[0u8; 8]`. Page size varies across
  filesystems and storage devices (512 B, 4 KiB, 16 KiB), so no fixed
  gap heuristic distinguishes an out-of-order flush from a non-zero byte
  at `+8`.
- **Tolerate `[0u8; 8]` followed by non-zero bytes or a zeroed 8-byte magic
  on closed segments too.** Rejected: a closed interior segment in `full` or
  `everysecond` mode is synced before rotation, so a zeroed magic or non-zero
  bytes behind a zeroed frame header in a closed segment indicates media
  corruption rather than an unsynced tail; keeping closed segments on the
  [ADR-1011](./1011-wal-recovery-recovers-torn-segments.md) `ShortPrefix` and
  `tail_is_zero` rules prevents silent log holes and durable-commit loss.

## Consequences

- Power-off crashes that persist unsynced WAL writes out of order recover
  the longest valid prefix and trim the torn tail instead of refusing
  open.
- `classify_segment_header` (`SegmentHeader`) replaces the boolean
  `is_torn_short_magic` in `relate/relate-storage/src/wal/scan.rs`;
  `tail_is_zero` stays scoped to closed segments.
- `INV-DUR-1` in `docs/verification/invariants.md` and the `Later
  references` note in
  [ADR-1011](./1011-wal-recovery-recovers-torn-segments.md) record the
  widened zero-header rule.
- The crash model's exhaustive and sampled sweeps now enumerate
  `Persistence::OutOfOrder` alongside the existing persistence kinds.
