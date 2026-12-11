---
type: adr
area: engine
claim: effa27ba6ef61b4221bbd5846e9ef1e82e593c0d
date: 2026-12-11
deciders: Relate maintainers
name: 0891-filtered-vector-candidate-source
status: proposed
tags:
  - executor
  - index
  - perf
  - search
title: A filtered vector search takes its candidates from the filter's range index when the filter is selective
REFERENCES:
  - "[[adr/0256-vector-search-flat-scan-rewrite]]"
  - "[[adr/0424-vector-binary-companion]]"
  - "[[adr/0678-search-complex-patterns-and-entity-constrained-window]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0791-parallel-morsel-driven-execution]]"
  - "[[adr/0879-parallel-vector-scan]]"
---

# 0891: A filtered vector search takes its candidates from the filter's range index

## Context

A vector search with an inner filter —
`SEARCH n IN (VECTOR INDEX idx FOR $q WHERE n.userId = $u LIMIT k)` — scores
**every** carrier of the index and gates each candidate through the filter
as it would enter the top-k window
([ADR-0256](./0256-vector-search-flat-scan-rewrite.md),
[ADR-0678](./0678-search-complex-patterns-and-entity-constrained-window.md)).
The scan enumerates the index's whole population as an id slice and hands
it to the exact fold (or the binary companion's two stages), serial or on
the morsel pool ([ADR-0879](./0879-parallel-vector-scan.md)). The filter
changes which survivors the window keeps; it never changes which carriers
are scored.

Measured on a release build, 100,000 nodes of one label, 50 distinct filter
values, cosine, the filter property carried by the index (`WITH [n.userId]`):

| shape | 8 dimensions | 384 dimensions |
| --- | --- | --- |
| unfiltered | 26 ms | 170–280 ms |
| filtered, no range index on the filter property | 40 ms | 170–280 ms |
| filtered, range index on the filter property | 40 ms | 170–280 ms |

All three score 100,000 vectors; a range index on the filter property
changes nothing, though the filter selects 2,000 of the 100,000 carriers
(2%). The latency of a filtered search therefore tracks the rows of the
label, not the rows the filter keeps. `PROFILE` shows the same operator for
the filtered and the unfiltered search (10 db hits, 10 nodes).

The existing pieces already cover most of the job. The exact fold is fed
by an **id slice** (`exact_pool::node_window` takes the ids it scores); the
filter gate is re-applied to every scored candidate; a range index answers
an equality or `IN` seek for a property and reports its cardinality
(`lookup_range_seek`, `range_seek_cardinality`). What is missing is the
choice of which id slice to score.

Out of scope, and a separate decision: **approximate (ANN) vector search.**
Relate scores exactly today (the flat scan and the binary companion's exact
rerank); the reference implementation answers from an approximate graph
index with the filter evaluated inside it. A sublinear index changes the
answer contract (approximate ids), the build and update cost and the
storage format, and belongs to its own proposal for the maintainers. This
decision only makes the exact scan proportional to the rows the filter keeps
when the filter can say so cheaply.

## Decision

1. **The candidate id slice is chosen, not always the population.** When a
   vector search has an inner filter, the executor may replace the
   population id slice with the ids a range-index seek returns for one
   *seekable conjunct* of the filter, intersected with the index's own
   population (so the index's label and property policy still decide who is
   a carrier). Everything downstream is unchanged: the same exact fold or
   companion stage, the same total order `(score desc, id asc)`, the same
   per-candidate filter gate (decision 3), the same window growth for an
   outer `WHERE` ([ADR-0678](./0678-search-complex-patterns-and-entity-constrained-window.md)).
2. **Seekable conjuncts and the cost rule.** A conjunct is seekable when it
   is an equality or `IN` comparison of a node property whose label has a
   range index over exactly that property and whose right-hand side is
   evaluated for the input row (a literal or `$param`). The executor asks
   the index for the conjunct's seek cardinality first; it pre-filters when
   `seek_count × PRE_FILTER_FACTOR ≤ population_count` (initial factor 2:
   the seek must keep at most half the carriers) and, among several
   seekable conjuncts, takes the one with the smallest count. Otherwise —
   no index, an unselective filter, a non-seekable filter (range
   comparison, `EXISTS`, entity-set `IN`) — the population slice is used
   exactly as today: **scan-then-filter is the fallback, never removed.**
   The factor is a constant in one place, set from the perf gate below.
3. **Answer equivalence by construction.** The pre-filter only narrows the
   candidate set to a superset of what the filter would keep — every
   candidate still passes through the full filter gate — so the answer is
   exactly the scan-then-filter answer (ids, score bits, tie order). The
   window-growth loop sees the same candidates in the same order.
4. **No new operator, rung or predicate compiler.** (a) A similarity top-k
   is not expressible with `Scan`, `Filter`/`NodeBytecode`, `ExpandInto`,
   `HashJoin`, `SemiMasker` or `Aggregate` — the per-row computed score and
   the bounded window ([ADR-0879](./0879-parallel-vector-scan.md) decision
   10 states why); what *is* expressible with the existing machinery is the
   candidate id set, and that comes from the existing range-index seek,
   masked against the existing population enumeration. (b) It subsumes and
   deletes no bespoke rung: the vector scan arm already exists and keeps
   both of its modes; this adds one choice in front of it. (c) It adds no
   predicate subset: the seek reads the prepared comparison the filter
   already carries, and the gate stays the existing `node_filters_pass`.
5. **Declines are observable.** `PROFILE`'s vector counters record whether
   the candidates came from the population or a pre-filter and the
   candidate count, so a silent decline to the population scan is visible
   (the same discipline as the companion's decline,
   [ADR-0424](./0424-vector-binary-companion.md)).
6. **Parallel pool and companion compose.** The pre-filter hands a smaller
   id slice to the same `run_chunks_parallel` drive; the volume gate
   (`MIN_PARALLEL_WORK_UNITS`) prices the *candidate* slice, so a small
   pre-filtered slice runs serially and pays no pool cost. The companion
   serves the pre-filtered ids by restricting its stage 1 to the slice; if
   that restriction cannot be made exact it declines to the exact fold,
   observable per decision 5.
7. **Relationship indexes and the over-fetch fallback.** Relationship
   vector indexes keep their sweep. Where no index serves the filter, the
   existing window-growth behaviour (fetch, filter, widen the window until
   `skip + limit` survivors exist or the population is exhausted) is the
   over-fetch fallback; this decision does not change it.

## Proof

- **Answer equivalence:** differential tests against the scan-then-filter
  plan on the same store: equality, `IN`, conjunctions with a
  non-seekable conjunct, a seekable conjunct whose value matches nothing,
  filters on a property the index also carries and one it does not, a
  pre-bound outer `WHERE`, a window larger than the candidate set, ties.
- **Plan shape with the syntactic perturbations:** `PROFILE` counters show
  the pre-filter source for the inline `WHERE` and the clause `WHERE`, the
  `$param` and the literal right-hand side, the reversed comparison
  (`$u = n.userId`), and `IN` with a one-element list; and the population
  source for an unselective value, no range index, and a range comparison —
  none silently declines.
- **Perf gate:** the 100,000-node, 50-value shape above at 8 and 384
  dimensions, with and without a range index, plus a 2% / 25% / 60%
  selectivity sweep fixing `PRE_FILTER_FACTOR`; the query-latency suite's
  vector queries and a vector micro-benchmark must show no query worse than
  +5% (the unfiltered and population-scan paths run the same code as
  today). Target: the filtered search at 2% selectivity within 1.2× of an
  unfiltered search over a population of the same size as the filtered set.

## Consequences

- A filtered vector search over a selective filter with a range index costs
  what scoring the kept rows costs, not the label's rows; every other shape
  is unchanged.
- The scan's cost model gains one number (the seek cardinality); the
  threshold is a single constant, retuned from the gate, not a planner
  statistic.
- Writing a range index to speed a filtered vector search becomes
  documented guidance; the `SEARCH` section of the Cypher reference and the
  `PROFILE` counters gain the new rows.
- ANN remains a separate, larger decision (see Context).
