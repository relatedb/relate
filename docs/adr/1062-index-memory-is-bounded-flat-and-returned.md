---
type: adr
area: engine
claim: d9c56738a1e2bbdeea7d51d02b3546fe43b9e58a
date: 2026-12-28
deciders: Relate maintainers
name: 1062-index-memory-is-bounded-flat-and-returned
status: accepted
tags:
  - index
  - memory
  - testing
  - ci
title: An index's memory is bounded per entry, flat under churn and returned on drop and close
REFERENCES:
  - "[[adr/0289-graph-shape-memory-pins]]"
  - "[[adr/0539-memory-shape-gate]]"
  - "[[adr/0969-every-statement-runs-under-a-retained-memory-meter]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1051-breaker-meter-coverage]]"
---

# 1062: An index's memory is bounded per entry, flat under churn and returned on drop and close

## Context

An index is memory the engine holds for as long as the database is open, so a
leak in one is paid by every query that follows. The memory checks that exist
look at statements ([ADR-0969](./0969-every-statement-runs-under-a-retained-memory-meter.md),
[ADR-1051](./1051-breaker-meter-coverage.md)) or at a store loaded with plain
properties ([ADR-0539](./0539-memory-shape-gate.md)); the shape pins of
[ADR-0289](./0289-graph-shape-memory-pins.md) default to
no index at all. Of the index kinds the engine builds (range on a node and on
a relationship, text, fulltext, point, vector, and the structure that backs a
uniqueness constraint) only the range and text kinds had any memory test, and
the fulltext and vector kinds are built on the first query that reads them, so
a test that never reads them measures an index that does not exist yet. Index
construction is the one breaker the statement meter does not charge.

## Decision

Memory held by an index is checked in three tiers, each with a stated band and
a runtime budget. This decision lands the first tier; the second and third
land as their own changes citing this one.

**Tier 1, per pull request, deterministic.** One test binary,
`relate/relate/tests/index_memory.rs`, measures with the workspace's counting
allocator (`relate_test_support::counting_alloc`), never resident set size, so
a run repeats exactly. It is its own binary because it installs a global
allocator, and it holds one serial test because the counters are process-wide.
For each index kind, on generated data, it checks:

- *Cost per entry.* The live bytes an index holds per indexed entity, taken as
  the slope between a build over 2,000 and one over 8,000 entities, against a
  committed per-kind baseline. A rise of more than 3% (plus half a byte) fails; a
  fall of more than 3% also fails until the baseline is lowered, so the
  baseline only goes down.
- *Churn flatness.* Rewriting every indexed value, repeatedly, does not raise
  the floor of the live bytes by more than 8 KiB over eight rounds after eight
  warm-up rounds.
- *Drop and create flatness.* The same bound over 64 rounds of repeated
  `DROP INDEX` and `CREATE INDEX` (cheap, and a leak there grows in doubling
  steps that a short series misses).
- *Reopen flatness.* The same bound over repeated open and close of a store
  holding the index.

A series is read as the floor of two readings at its start, its middle and its
end, and its growth is the smaller of the two lifts. A leak lifts the floor in
both halves; a table that grows once lifts it in one half only. The
uniqueness structure grows like a hash table on the process-wide secret hash
seed (client-keyed tables use it by design,
[ADR-0355](./0355-fxhash-core-maps-and-interned-domain-reads.md), and a test
cannot pin it), so the round at which it grows by one 64 KiB step varies from
process to process (round 8 to 59 in 40
processes, never twice within eight rounds): the verdict is built so that one
such step cannot fail a run, and the warm-up of eight rounds covers its first,
larger growth (done by round 5 in every process measured). A two-phase rhythm lifts
neither half, so it does not fail the run either. Every kind that builds lazily has its build forced by one query before it
is measured, and the test asserts the query found an entry, so a lazy index is
never measured as free. The data is generated per kind with distinct values;
a range index on a relationship property is catalog-only today (no plan reads one, so the engine keeps no structure for it), and its case pins that cost at zero; the relationship kind runs on a relationship property and the others on a node
property, and the reopen series runs against a native directory store after a
checkpoint.

Two kinds are known to keep memory every create/drop cycle (see below); they
sit on a list that only shrinks, and the run fails when a listed kind turns flat
or an unlisted one grows. The test proves itself: its judges are run on synthetic series and on a real
leak (4 KiB kept per round through the real allocator) and must read red. The
failure message names the rule, the fix and the escalation: a baseline or
budget is never raised to pass, it goes to the human driver.

**Tier 2, nightly.** The memory-shape loadtest gains a leg with the index knobs
of [ADR-0289](./0289-graph-shape-memory-pins.md) set above
zero and its own frozen baseline, frozen through the existing baseline
workflow.

**Tier 3, nightly.** Many-iteration loops per surface (C ABI handle create and
free with many queries, the Python binding, a WebAssembly instance, HTTP and
MCP request loops) each with a bound on resident set size or allocator bytes.

### Runtime budget and band

Tier 1 runs in about 10 seconds of test time on a laptop and adds one
linked binary to the `relate` crate's tests; it runs in the engine test shard.
Its numbers repeat exactly on a deterministic run: three runs gave identical
output apart from the elapsed time. The 3% band exists for allocator-capacity
differences between platforms and toolchains, not for run-to-run noise.

## Alternatives considered

- **Resident set size instead of the allocator.** Rejected for the per-pull-request
  tier: resident set size varies run to run (the open churn test is `#[ignore]`d
  for that reason), so it cannot gate a pull request. It stays the tool of the
  nightly tiers.
- **Fold the cases into the meter oracle.** Rejected: the oracle measures
  statements and holds its own corpus; an index lives beyond a statement and is
  measured across drop, rewrite and reopen.
- **A larger flatness budget.** Rejected: a leak of a few hundred bytes per
  cycle matters over a long-lived process, and the first run found two (a
  relationship range index and a vector index each keep a few hundred bytes
  per create-and-drop cycle, growing in doubling steps). The long drop/create
  series catches them, and they are listed until fixed.

## Consequences

- A change that raises an index's per-entry memory, or lets one grow under
  churn, drop or reopen, fails the pull request that makes it.
- A leak below roughly 2 KiB per round of churn, or per reopen, is not seen in
  eight rounds; the drop/create series is the sensitive one.
- The two known drop/create leaks are listed and ticketed; fixing one turns its
  list entry red until the entry is removed.
- The built-in lookup indexes cannot be dropped and are not a case.
- Tiers 2 and 3 are not part of this change.
