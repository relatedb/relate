---
type: adr
area: engine
claim: 5a5f2c3567d731582d47de04c6126265cea025c9
date: 2026-12-28
deciders: Relate maintainers
name: 1061-omit-declared-index-reverse-maps-on-fixed-readonly-open
status: accepted
tags:
  - index
  - memory
  - perf
  - storage
title: Omit declared-index reverse maps on fixed read-only opens
REFERENCES:
  - "[[adr/0207-packed-text-trigrams]]"
  - "[[adr/0440-follower-writer-toggle]]"
  - "[[adr/0500-store-target-and-load-source]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# 1061: Omit declared-index reverse maps on fixed read-only opens

## Context

Every declared `RANGE` index (`RangeIndex`) maintains two reverse maps
(`by_node: HashMap<NodeId, RevKeys<OrderKey>>` and
`eq_by_node: HashMap<NodeId, RevKeys<GroupKey>>`), and every declared
`TEXT` index (`GramIndex`, [ADR-0207](./0207-packed-text-trigrams.md))
maintains one reverse map (`by_node: HashMap<NodeId, Vec<Arc<str>>>`).
Those reverse maps exist solely so incremental `SET` and `DELETE` drains
can remove a node's prior keys without scanning the forward postings.
Query execution never reads them.

On a fixed read-only open — `OpenMode::ReadOnly` or `OpenMode::Ephemeral`
([ADR-0500](./0500-store-target-and-load-source.md)) — the handle never
accepts mutations and `Database::promote` refuses it
([ADR-0440](./0440-follower-writer-toggle.md)). Building the reverse maps
on a fixed read-only open wastes roughly 80–120 B per indexed node in both
resident memory and open-time peak memory, plus the key clones and
`HashMap` insertions during index rebuild.

This is a mode-selected storage specialisation governed by
[ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md).

## Decision

1. **Skip building reverse maps on fixed read-only opens.** When
   `OpenMode::is_fixed_read_only()` holds (`OpenMode::ReadOnly` or
   `OpenMode::Ephemeral`), the store open marks the loaded `Graph` to omit
   declared-index reverse maps before `rebuild_indexes()` runs. During
   materialisation (`RangeIndex` and `GramIndex`), postings are written
   only to the forward maps (`order`, `eq_only`, `grams`), leaving
   `by_node` and `eq_by_node` empty and never allocated.
2. **Writable and follower opens are unchanged.** `OpenMode::Writable` and
   `OpenMode::Follow` (which applies replayed commits and can promote to a
   writer under [ADR-0440](./0440-follower-writer-toggle.md)) keep building
   the reverse maps as before.
3. **Diagnostic off-switch ([ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md) point 2).**
   Setting `RELATE_KEEP_READONLY_REVERSE_MAPS=1` (read once at open;
   unset, blank, or `0`/`false` enables omission; any other non-boolean
   value fails open with a typed error) stands the specialisation down so
   even fixed read-only opens run the general reverse-map build path.
4. **Differential test ([ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md) point 3).**
   An integration test opens the same multi-type, multi-index store
   (covering integers, floats, strings, temporals, durations, duplicate
   keys, equality-only values, and `TEXT` trigrams) in fixed read-only
   mode with the specialisation on and off, across both WAL-tail reopen
   and checkpoint reopen, and requires identical query answers while
   pinning that the reverse maps stay empty when omitted and populated
   when kept.

## Alternatives considered

- **Drop reverse maps after `rebuild_indexes()` completes.** Rejected:
  building the reverse maps during `rebuild_indexes()` and dropping them in
  `finish_open` still pays the full allocation, key-cloning, and peak-RSS
  cost during open. Skipping them during materialisation saves both peak
  and resident memory as well as open time.
- **Omit reverse maps on `OpenMode::Follow` too and rebuild on `promote`.**
  Rejected: a follower applies incremental WAL commits continuously, which
  already requires reverse-map removal on `SET`/`DELETE`.

## Consequences

- Fixed read-only opens (`OpenMode::ReadOnly`, `OpenMode::Ephemeral`) avoid
  allocating `RangeIndex::by_node`, `RangeIndex::eq_by_node`, and
  `GramIndex::by_node`, cutting both resident index footprint and open-time
  peak memory with zero impact on query paths.
- `RELATE_KEEP_READONLY_REVERSE_MAPS=1` provides a field fallback and
  bisection switch that restores the general build path without code
  changes.
