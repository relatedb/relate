---
type: adr
area: engine
claim: 8a2f7481286f233fed36d88869e380f0b2e9ba26
date: 2026-12-29
deciders: Relate maintainers
name: 1075-bounded-window-distinct-counts-from-range-index-keys
status: accepted
tags:
  - perf
  - indexes
title: Bounded-window distinct counts from range index keys
REFERENCES:
  - "[[adr/1019-range-index-extrema-null-guards-and-distinct-counts]]"
  - "[[adr/0611-index-backed-aggregates]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# ADR-1075: Bounded-window distinct counts from range index keys

## Context

[ADR-1019](./1019-range-index-extrema-null-guards-and-distinct-counts.md) admits `MATCH (n:L) [WHERE n.p IS NOT NULL] RETURN count(DISTINCT n.p)` as a low-cardinality walk over the live keys of the declared range index on `(L, p)`, and states that the statement has "no additional filters". A statement that adds a range predicate on the same property, such as `WHERE n.p >= 2 AND n.p <= 6`, therefore declined to the general path: a label scan feeding a hash-distinct set, `O(N)` time and memory in the labeled node count.

The same interval is already answered from the index for `min`/`max` ([ADR-1019](./1019-range-index-extrema-null-guards-and-distinct-counts.md) section 1): a validated `RangeWindow` whose ends agree on one key family bounds the walk.

## Decision

Widen the `Shape::DistinctCount` shape of ADR-1019 section 2 from "no additional filters" to "no filters other than a validated range window on `(var, key)`":

- The window is the one `RangeWindow` the bounded extrema use: conjuncts `<`, `<=`, `>`, `>=`, `=` of `n.p` against an `Int` or `String` literal or parameter, with redundant `n.p IS NOT NULL` guards skipped (`RangeWindow::from_filter_conjuncts`). Any other conjunct, or lower and upper ends of different key families, declines to the scan.
- The walk covers only the live keys inside the window, through the bounded ordered walk the extrema already use; an empty or inverted window counts zero.
- Unchanged from ADR-1019: the general path it shortcuts (the label scan with a distinct set), the admission gate `stored_keys <= live_label_size / 4`, the exactness window and snapshot checks, the cancellation tick, the `RELATE_INDEX_DISTINCT_COUNT` off switch, and the scan fallback.
- Differential testing extends ADR-1019 section 4: the generated datasets also run windowed statements over Int, String and mixed-type keys with the switch on and off and require identical answers; unit tests compare closed, half-open, exclusive, empty and equality windows with the forced scan.

## Consequences

- A windowed low-cardinality `count(DISTINCT n.p)` costs time proportional to the keys inside the window, with no distinct set.
- `PROFILE` bypasses the shortcut and runs the general plan. That plan performs its own range seek on the index, so `SHOW INDEXES` `readCount` rises by one under `PROFILE` as well as on an ordinary run; the read count alone does not tell the shortcut from the general plan, and the tests assert the shortcut's engagement directly.
- The recorded ADR-1019 text "no additional filters" is superseded for range windows on the counted property only.
