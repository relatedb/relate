---
type: adr
area: engine
claim: b0c809f9a60c7ee9e9e19956a0363fa3313999cc
date: 2026-12-30
deciders: Relate maintainers
name: 1085-point-nearest-scan-physical-operator
status: accepted
tags:
  - executor
  - index
  - perf
  - planner
title: Exact nearest as a streaming POINT operator on the physical plan
REFERENCES:
  - "[[adr/0018-concurrent-snapshot-reads]]"
  - "[[adr/0549-point-index-rtree-via-rstar]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0914-cached-physical-execution-plan]]"
  - "[[adr/0957-index-read-counters-and-profile-attribution]]"
  - "[[adr/0991-exact-nearest-over-the-point-index]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1033-filtered-nearest-over-the-point-index]]"
  - "[[adr/1083-ordered-index-access-through-planner-chosen-physical-operators]]"
---

# 1085: Exact nearest as a streaming POINT operator on the physical plan

## Context

Two accepted decisions serve `ORDER BY point.distance(n.key, origin) LIMIT k`
from the POINT index as interpreter rungs, each with its own recognizer,
gates and constants: the unfiltered arm of
[ADR-0991](./0991-exact-nearest-over-the-point-index.md) (a `k + skip` page
with a visit budget and an 8192 cap) and the filtered arm of
[ADR-1033](./1033-filtered-nearest-over-the-point-index.md) (one boolean
equality, a `min(bucket / 2, 512)` budget, a fourfold widening loop and the
`RELATE_POINT_FILTERED_NEAREST` switch). Both materialize the page's ids
before the window sorts them, and both decline every predicate beyond one
folded boolean equality: `OR`, `NOT`, arithmetic, a second equality and a
relation-free `WHERE` keep the whole-label scan.

[ADR-1083](./1083-ordered-index-access-through-planner-chosen-physical-operators.md)
moves ordered index access onto the composable operator layer of
[ADR-0914](./0914-cached-physical-execution-plan.md): the access path belongs
to the operator tree, chosen at compile time structurally and at open time by
cost, not to an executor arm. The nearest page is the one ordered class still
served by interpreter rungs.

## Decision

The two nearest rungs are replaced by one composable operator,
`PointNearestScan`, on the ADR-0914 physical plan.

### 1. Shape and composition

`Limit -> Filter(NodeBytecode) -> Project -> PointNearestScan` over one
labelled node pattern. The operator carries the label, the point property
key, the origin expression, a tie key, and — when the clause also has one —
the single-property equality it prices itself against.

- **Compile-time structure.** The clause's first `ORDER BY` key ascending is
  `point.distance(n.key, origin)` in either operand order; `origin` is a
  seek-constant point or a `point({x, y})` map of seek constants; the
  optional second key ascending is `id(n)` or one direct property of `n`;
  every other projected item is raise-free over `n` (the walk stops reading
  rows past the page, so an expression that could raise on a later candidate
  keeps the full scan, exactly the interpreter window's projection set); a
  `LIMIT` is present. Its bounds are literals or parameters, resolved and
  validated at open by the one page-bound rule — `LIMIT $k` and `SKIP $s`
  need no special case. Any other order has no operator yet and declines.
- **Open-time choice.** The operator serves only a view whose snapshot is the
  latest commit, with no write window and no pending writes
  ([ADR-0018](./0018-concurrent-snapshot-reads.md)); only a finite Cartesian
  2-D origin; only a drained, built pair. A single-property equality the
  clause also carries is priced against the page: the walk reads about one
  node per page row and a seek reads its equality bucket, so a bucket
  smaller than the page declines to the interpreter's seek plan. Every decline runs
  the interpreter's ordinary plan, which answers identically — there is no
  switch to flip, because the operator never changes an answer, only the
  reads.

### 2. Streaming and order

The walk is best-first over the R\*-tree with a lower bound per branch and
the engine's own distance per leaf. A leaf is final once the queue's next
lower bound is strictly greater than its distance; the pending band is sorted
by distance, then the tie value, then ascending node id — the order the
interpreter window produces (`ORDER BY` keys, then the id-ordered scan as the
stable fallback). Rows are therefore emitted in final answer order, and the
`Limit` above stops the walk at the page. A tie band is the operator's one
retained structure, bounded by the number of points at one distance — the
same tie completeness the rungs materialized. Dead and non-comparable leaves
are skipped inline: no widening round, no visit budget, no `k` cap, and no
decline on a sparse predicate — a filtered page just keeps streaming.

The walk's queue frontier, its one-distance band and the dead leaves of a
delete burst are charged to the workspace meter at their live size — every
pop or flush releases, so a long stream costs what it holds, never a running
total (ADR-0395). The band is one tie, so the retained state never grows with
the rows a filter above the walk drops; a tie that outgrows the statement
budget stops on the meter's typed limit refusal.

The tree holds every posted finite point; a node whose value is missing, not
a point, another coordinate reference system or 3-D has a null distance and
is not posted for ordering, so it sorts after every real distance. A page the
tree cannot fill (fewer comparable passing rows than the page) needs those
null-distance rows; the operator declines and the interpreter completes the
answer. A label carrying a malformed Cartesian point makes the scan raise, so
the operator declines and the scan raises.

### 3. Exactness and the fallback

Every leaf is revalidated at the statement snapshot before it is offered;
dead leaves are remembered only while the snapshot is the latest and no write
ran since, and are unposted once 256 are remembered. A write that lands
before the walk holds the pair's read guard moves the write epoch or the
latest commit past the statement snapshot, and the walk declines; once the
guard is held a concurrent drain cannot mutate the pair, so the stream is
exact at the statement snapshot.

A nearest plan is always answered materialized, never streamed batch by
batch: a decline can arrive after a correct prefix has been produced, and
only a result the consumer has not yet seen can be re-answered by the
interpreter from the same statement snapshot. `PROFILE` records nothing for a
declined attempt; the interpreter's own narration is the statement's.

### 4. Narration

One node read per leaf examined, one index read per served page
([ADR-0957](./0957-index-read-counters-and-profile-attribution.md)), and the
served index named on the `MATCH` operator. An uncached statement whose
plan contains the operator — a `PROFILE`-prefixed one, most of them —
compiles the same physical plan a cache miss does, so the operators actually
run narrate the metrics
([ADR-1083](./1083-ordered-index-access-through-planner-chosen-physical-operators.md) §S1).

### 5. Retirement

`OrderBasis::Nearest`, `nearest_basis`, `nearest_target`, `nearest_arm`,
`nearest_page`, the filtered-nearest switch, the walk's page materialization
with its retry rounds and visit budget, and the `MAX_K` page cap are deleted;
[ADR-0991](./0991-exact-nearest-over-the-point-index.md) and
[ADR-1033](./1033-filtered-nearest-over-the-point-index.md) are superseded.

## Alternatives considered

- **Widen the filtered rung** (more predicate shapes, a bigger budget).
  Rejected: each shape adds a recognizer and constants; a `Filter` above the
  walk expresses every predicate the bytecode compiles with none.
- **Scan plus a top-k operator.** Rejected for this class: it reads the whole
  label; the tree already yields the order. A `TopK` operator remains the
  right home for an order the tree cannot provide.
- **Keep the page and sort it above the operator.** Rejected: the operator
  emits answer order directly; a sort would re-read every page row and grow
  the retained state a page-sized window does not need.
- **Serve the null-distance tail in the operator.** Rejected: it needs a
  bounded top-k over the non-comparable rows, which is the `TopK` operator's
  job, not the walk's; the interpreter answers that page exactly meanwhile.

## Consequences

- Every predicate the bytecode compiles composes with the walk: inline or
  clause `WHERE`, `OR`, `NOT`, a parameter or a literal, a second equality, a
  relation-free residual. Answers are identical to the scan's, ties included,
  before and after edits and at any page size.
- Views and pages the tree cannot serve (a pinned older snapshot, transactions
  carrying scratch writes, a null-distance tail, a non-Cartesian origin)
  execute the interpreter's ordinary plan; those keep the scan's cost.
- The interpreter's nearest rung and its switch are gone; nothing re-checks a
  nearest shape at the executor arm.
- Reversal is bounded: the operator is one physical plan node and the
  deleted rung's differential fixtures are the operator's tests.
