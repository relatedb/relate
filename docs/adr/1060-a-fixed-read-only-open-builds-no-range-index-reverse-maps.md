---
type: adr
area: engine
claim: 0851e719a906ed6b97498214b3c70d24593ee707
date: 2026-12-28
deciders: Relate maintainers
name: 1060-a-fixed-read-only-open-builds-no-range-index-reverse-maps
status: accepted
tags:
  - executor
  - index
  - memory
  - perf
title: A fixed read-only open builds no RANGE index reverse maps
REFERENCES:
  - "[[adr/0018-concurrent-snapshot-reads]]"
  - "[[adr/0136-read-only-open]]"
  - "[[adr/0500-store-target-and-load-source]]"
  - "[[adr/0519-diagnostic-pattern-engine-switch]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# ADR-1060: A fixed read-only open builds no RANGE index reverse maps

## Context

A node RANGE index keeps two views of its postings. The forward view is
the ordered map from an order key to the ids posted under it, plus the
equality side map for values whose order key cannot answer `=`. The
reverse view is two per-node maps (`by_node`, `eq_by_node`) from a node id
to the keys it was posted under. The reverse view has one job: when a node
is re-posted, a drain removes the node's earlier postings by looking its
keys up, instead of scanning every key in the index
([ADR-0018](./0018-concurrent-snapshot-reads.md) posts every version's
value, so a re-post must retire the earlier ones).

The reverse view is written by every post and read by exactly two things:
the drain (`order_remove_node`, reached through `post_pair_node` for a
dirty-marked node) and the memory census. Every indexed node pays for an
entry in it: a hash-table slot, the inline key, and for a temporal duration
a second boxed payload. That is a large share of the per-node cost of the
index, on stores that are only ever read.

A fixed read-only open ([ADR-0136](./0136-read-only-open.md); the frozen
reader and the turn-into-memory open of
[ADR-0500](./0500-store-target-and-load-source.md)) never writes, never
checkpoints, never follows and cannot be promoted. It loads once, builds
its indexes once from the final graph, and serves reads. No pair is ever
dirty-marked afterwards (marking is a write-path act), so no drain runs and
the reverse view is never read. It is dead weight there.

## Decision

The reverse maps are the general path: every RANGE index builds them. A
fixed read-only open takes a declared shortcut and builds none.

- **The mode is a type.** `ReverseMaps` is an explicit two-variant enum,
  `Tracked | Untracked`. A RANGE index holds its reverse state as an enum
  whose `Tracked` variant owns the two maps and whose `Untracked` variant
  owns nothing, so an untracked index cannot carry a stale or half-filled
  map. Construction is the only place the mode is chosen.
- **Resolved once at open.** The open mode and the diagnostic switch resolve
  to a `ReverseMaps`: `Untracked` only for `auto` on a fixed read-only open,
  `Tracked` for every other open (writable, follower, and every open with
  the switch `on`). The facade holds the value for the load phase of that
  open. The storage layer builds the graph and its indexes before it hands
  the graph back, so the mode travels on the open's load scope (a field beside
  the load thread count and the transient tracker, inherited by load
  workers), and every RANGE index built inside it takes the mode at
  construction. An index built outside
  any scope is tracked. Nothing public changes: no option, wire shape,
  result metadata or CLI flag carries it.
- **Posting skips the reverse write.** When untracked, `post` and
  `remember` write the forward maps only.
- **A drain while untracked is an invariant failure, not a no-op.**
  `order_remove_node` returns a typed `UntrackedDrain` error and touches
  nothing; the index's drain hook turns that into a panic that states the
  invariant (a fixed read-only open never drains). Silently skipping the
  drain would leave stale postings behind and answer wrongly. The initial
  build of a pair never drains (it posts nodes that were never posted), so
  it uses a post that does not run the drain.
- **The census counts what exists.** An untracked index contributes zero
  bytes and zero entries for the maps it does not hold.
- **Scope.** Only the node RANGE index has these maps. Relationship
  equality postings, TEXT, POINT and vector structures are separate
  structures and unchanged.

### The off switch

`RELATE_RANGE_REVERSE_MAPS=auto|on`, read once at `Database::open` and
resolved with the open mode, the shape of `RELATE_PATTERN_ENGINE`
([ADR-0519](./0519-diagnostic-pattern-engine-switch.md)): unset, blank and
`auto` take the shortcut where it applies; `on` builds the maps on every
open, a fixed read-only one included, so the general path can be run
against any store. Any other value fails the open with `Error::Semantic`
naming the variable and both accepted values (`invalid
RELATE_RANGE_REVERSE_MAPS: ...; expected auto or on`). Diagnostic only:
never Cypher syntax, no per-statement spelling, no stability promise. It is
documented beside `RELATE_PATTERN_ENGINE` in the CLI and Rust API specs.

### Differential test (ADR-1010)

A standalone test binary (the variable is process-global) builds stores
over generated schemas that vary the label, the key name, the node count
(across the one-id and many-id posting boundary) and the value mix (ints,
floats, strings, temporals inside and outside the order-key window, zoned
datetimes, durations, NaN, lists and booleans). For each store, after a
checkpoint and after a write-ahead-log replay, a read-only open under
`auto` and under `on` must answer every range-index read identically, and
identically to the same data under an unindexed label. A census test pins
that the maps are empty on a fixed read-only open and populated on a
writable open, a follower, and a read-only open under `on`. Unit tests pin
the typed error and the unchanged forward maps.

## Alternatives considered

- **Build the maps, then drop them after the load.** Simple, and the
  resting footprint is the same. Rejected: the load's transient peak still
  includes the maps, and the peak is what sizes a read-only deployment.
- **Keep the maps and shrink them** (a flat vector, a narrower key).
  Worthwhile for the opens that drain, but it still charges a read-only open
  for a view it never reads. Not exclusive with this decision.
- **A boolean on the index.** Rejected: the maps would still exist as empty
  fields, and a drain on an index that skipped its posts would silently
  remove nothing. The enum makes the state own the data.
- **Make the drain a quiet no-op when untracked.** Rejected: a stale
  posting answers a read wrongly and nothing would say so.
- **Pass the mode through the storage open API.** The graph is a `Default`
  value built generically inside the storage layer; threading a parameter
  through every codec and loader for one knob is a much wider change than
  the load scope that already carries the open's thread count and tracker.

## Consequences

- A fixed read-only open of a store with node RANGE indexes holds the
  forward postings only. The saving is per indexed node and is measured in
  the pull request that lands this decision.
- The reverse maps are absent from the load's transient peak as well as
  from the resting footprint, because they are never built.
- A future open mode that writes or follows a store must resolve to
  `Tracked`. The resolution is one exhaustive match on the switch and the
  fixed-read-only fact, so a new mode is a compile-time decision, and an
  untracked index reached by a drain stops the process with the invariant
  stated rather than answering from stale postings.
- The switch is the diagnostic path back to the general implementation for
  any store, and the differential test keeps both paths answering alike.
