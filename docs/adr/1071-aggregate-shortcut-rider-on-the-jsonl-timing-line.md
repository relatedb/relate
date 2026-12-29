---
type: adr
area: cli
claim: ab5de95419609d453f50c21336898032bc75dfc6
date: 2026-12-29
deciders: Relate maintainers
name: 1071-aggregate-shortcut-rider-on-the-jsonl-timing-line
status: proposed
tags:
  - index
  - observability
  - output
  - result-metadata
title: The jsonl timing line names the index-backed aggregate that answered
REFERENCES:
  - "[[adr/0540-phase-timing-envelopes-and-fine-split]]"
  - "[[adr/0581-jsonl-timings-opt-in]]"
  - "[[adr/0957-index-read-counters-and-profile-attribution]]"
  - "[[adr/1019-range-index-extrema-null-guards-and-distinct-counts]]"
---

# ADR-1071: The jsonl timing line names the index-backed aggregate that answered

## Context

An aggregate over one indexed label and property can be answered from a
RANGE index or an equality posting instead of a scan: a distinct count, the
count/min/max folds, a bounded extremum, and a grouped count (the shortcuts of
[ADR-1019](./1019-range-index-extrema-null-guards-and-distinct-counts.md) and
its neighbours). A person tuning such a query needs to know which one served
a given statement.

The existing signals do not say. `SHOW INDEXES` carries a per-index
`readCount` ([ADR-0957](./0957-index-read-counters-and-profile-attribution.md)),
which is process-wide: with other clients active a counter delta cannot be
attributed to one statement. `PROFILE` runs a different path and is documented
not to report the ordinary path's reads, so it cannot answer for the
ordinary run.

Reproduced on current `main` (CLI, in-memory store, 4096 nodes labelled `N`
with RANGE indexes on `i` and `k`, `relate query --jsonl --timings`): the
`readCount` of the `k` index reads 0 before an ordinary
`MATCH (n:N) WHERE n.k IS NOT NULL RETURN count(DISTINCT n.k)`, 1 after it,
and still 1 after the same statement under `PROFILE`. The statement's own
output names no index.

The surface that exists for per-statement facts about one run is the
terminal line of `--jsonl --timings`
([ADR-0581](./0581-jsonl-timings-opt-in.md),
[ADR-0540](./0540-phase-timing-envelopes-and-fine-split.md)):
`{"timings": {...}, "planCache": "..."}`. The CLI spec documents the
`timings` object as milliseconds only (`elapsed_ms`, `parse_ms`, ...), each a
non-negative number. `planCache` is already a non-time fact that rides the
line as a sibling of `timings`.

## Decision

1. **A new keyed member on the terminal line.** Under `--jsonl --timings`, a
   statement that an index-backed aggregate answered adds one member,
   `aggregateShortcut`, to the terminal line, beside `planCache`. It is not
   nested inside `timings`: that object stays all-numeric milliseconds, so a
   consumer that sums or iterates its values keeps working. Existing members
   keep their names, types and order; the member is absent when there is
   nothing to report. This is additive under the spec's rule that new fields
   may be added and existing ones are never renamed.

2. **Shape.** One object, stable keys, camelCase:

   | Key | Type | Meaning |
   | --- | --- | --- |
   | `path` | string | `distinctCount`, `folds` (count/min/max), `boundedExtrema` or `grouped` |
   | `index` | string | `RANGE`: a declared RANGE index; `EQUALITY`: the engine's equality posting for the label and property, which is not a declared index (ADR-0957 decision 2) |
   | `label` | string | the label of the answering pair |
   | `property` | string | the property key of the answering pair |
   | `indexName` | string, optional | the catalog name; present only when `index` is `RANGE` and exactly one declared single-label node RANGE index covers that label and property, absent when none or several do |

   Values come from the statement's own schema, never from a fixed
   vocabulary; the closed sets are `path` and `index`, serialized from enums.

3. **What "answered" means.** The member reports the first index-backed
   aggregate, in execution order, that returned its answer in the statement.
   A shortcut that declined to the general path reports nothing, and so does
   a discarded attempt that is retried: the slot is cleared before each
   attempt. Statements with several shortcut aggregates report only the
   first; the member is an object, not a list, so the shape does not change
   if a later decision widens it. A scan, a column-store answer, `EXPLAIN`,
   `PROFILE` and `--classify` omit it. It is an execution fact: not a time,
   not an estimate, and not a count of physical reads.

4. **Opt-in, and free when off.** The collection is armed only for a CLI run
   with `--jsonl --timings`, the one mode where the terminal line is itself
   opt-in. Every other mode and every library or client call arms nothing.
   Disarmed, a query allocates nothing for it and its hot path does one
   already-present pointer test, taken only when a shortcut has just
   produced its answer. The implementation adds no per-row work and no
   retained state. The index-name lookup runs only when armed. The change
   must leave the perf-det exact work counts and the query-latency bands
   unchanged, measured with the member off.

5. **Not a separate surface.** No new flag. `--timings` already means "append
   the per-statement terminal line", and `planCache` already shows that line
   is not times only; a second opt-in for one diagnostic member would add a
   flag and a second terminal-line shape for the same stream. A general
   diagnostics flag is a decision for the ADR that adds a second diagnostic
   member; it would keep this member's key on the line.

6. **Scope.** CLI `--jsonl --timings` only. `--json`, `--mode envelope` and
   `--toon` carry their timing riders unconditionally, so arming collection
   there would put the cost on every statement; they omit the member. The
   other surfaces (Rust, Python, C, Bolt, HTTP, MCP, WASM) do not expose it.
   This is a deliberate exception to the rule that result metadata stays
   aligned across surfaces: the member needs a per-statement slot on the
   connection, and widening it to the other surfaces is a later decision once
   a second consumer exists. The Rust method that arms the slot is public
   but hidden from the generated docs and carries no stability promise
   beyond the CLI's use of it.

7. **`PROFILE` is unchanged.** Its plan, `Details` text and database-hit
   figures are not touched by this decision.

8. **Docs and tests.** The change documents the member in
   `docs/api/cli/spec.md` (the jsonl section and the `--timings` row of the
   flag table) and in the CLI skill reference that names `--timings`
   (`agent-safety.md`), with one example. It tests, end to end through the
   CLI: the member names the `RANGE` index and its catalog name on a
   distinct count; is absent for a scan, under `PROFILE`, without
   `--timings`, and in the other modes; omits `indexName` when two RANGE
   indexes cover the pair; reports the first of two aggregates; and that the
   answers are identical with and without `--timings`.

## Alternatives considered

- **Nest it in `timings`** (`timings.aggregateShortcut`). Rejected: the
  documented contract of that object is numeric milliseconds, so an object
  member can break a consumer that iterates it, which is a behavioural
  change to an existing public shape. A sibling of `planCache` is additive.
- **A separate flag or mode** (for example `--diagnostics`). Rejected for
  one member: a new public flag, a second terminal-line shape, and a
  decision about how it composes with `--timings`, for no consumer that
  needs the two apart. Revisit at the second diagnostic member.
- **Count it in `PROFILE`.** Rejected: `PROFILE` runs another path on
  purpose, so a read figure there would be synthetic or estimated, which is
  what the reporter asked not to see.
- **Per-statement read counts or a counter delta.** Rejected: a delta is not
  attributable under concurrent clients, and ADR-0957 keeps the counter a
  per-lookup process tally, not a per-statement one.
- **Always on in every mode.** Rejected: it would put an allocation and an
  index-name lookup on every ordinary statement for a figure most runs never
  read.
- **A list of every shortcut in the statement.** Deferred: the object shape
  leaves room, and no use is known yet.

## Consequences

- The member is a CLI-only additive field; a consumer that ignores unknown
  terminal-line members is unaffected. No existing key, type or order
  changes, so nothing here is a breaking change to a public surface.
- A person can attribute one statement's answer to one index without
  reading a process-wide counter.
- The Rust crate gains a hidden public type and method; the documentation
  states they are CLI plumbing. That is a semver-additive change.
- Surfaces other than the CLI stay without the member until a later ADR.
- The first-wins rule means a statement with several shortcuts reports
  one of them; a person who needs all must split the statement.
