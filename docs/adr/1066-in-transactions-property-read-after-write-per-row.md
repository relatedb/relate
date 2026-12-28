---
type: adr
area: engine
claim: 2449ba69b90f6ad69cd200fa31ee8c91256470c5
date: 2026-12-28
deciders: Relate maintainers
name: 1066-in-transactions-property-read-after-write-per-row
status: accepted
tags:
  - executor
  - semantics
  - transactions
title: CALL { … } IN TRANSACTIONS — a body reading a property an earlier clause writes runs per row
REFERENCES:
  - "[[adr/0210-call-in-transactions-batching]]"
  - "[[adr/0669-in-transactions-batch-pass]]"
  - "[[adr/0748-in-transactions-mixed-bodies-run-per-row]]"
---

# 1066: CALL { … } IN TRANSACTIONS — a body reading a property an earlier clause writes runs per row

## Context

ADR-0669 gave an `IN TRANSACTIONS` body the **batch pass** and
ADR-0748 narrowed it: a body whose *graph* reads and writes sit at
different clause positions — or that carries a procedure call — runs
per row, because the pass runs clause *k* for every row of the batch
before clause *k+1* starts, where Neo4j's nested loop finishes each
row's whole body first. ADR-0748's read evidence is structural: a
`MATCH`/`MERGE` pattern verdict, or a graph-reading expression. A
property read on an already-bound variable — `g.v` — is neither, so a
body of plain update clauses whose later clauses read properties the
earlier ones write kept the pass and answered differently from Neo4j
at every batch size above one row (found by differential testing,
Relate 1.7.0 vs Neo4j 2027.01):

```cypher
MATCH (g:Genre {name: 'SciFi'})
UNWIND [1, 2, 3] AS i
CALL (g, i) {
  SET g.v = coalesce(g.v, 0) + i
  SET g.w = coalesce(g.w, '') + toString(g.v)
} IN TRANSACTIONS OF 5 ROWS
```

Relate answered `{v: 6, w: "666"}` — the second `SET` runs after every
row's first `SET`, so each of its three evaluations reads the final
`v = 6`. Neo4j — and Relate's own plain `CALL (g, i) { … }` without
`IN TRANSACTIONS`, which is the same per-row machinery the per-row
path uses — answer `{v: 6, w: "136"}`: row *j*'s second `SET` reads
only rows ≤ *j*'s first-`SET` writes. A **single-clause** body stays
coincident on the pass (measured, both engines): the clause's operator
processes rows sequentially on both paths — ADR-0669's within-clause
rule — so `CALL (g, i) { SET g.v = coalesce(g.v, 0) + i } IN
TRANSACTIONS` accumulates `v = 1, 3, 6` identically either way. The
divergence is exactly a read at clause position *k* of state a
*different* position *j < k* writes — ADR-0748's position rule, at
property granularity.

## Decision

The parity exclusion widens from graph-structure evidence to
**property evidence**, folded in the same single walk
(`clause_evidence`) that ADR-0748's facts come from, attributed to the
same clause positions (a nested body's — a `CALL { … }` body, a `WHEN`
branch, a `FOREACH` body, an expression subquery — evidence lands on
its hosting clause's slot):

- a **property read** is a static access `var.key`, a dynamic access
  `var[key]` (any key of `var`), a call on a variable argument to one
  of the function registry's **entity-state readers** — `properties`,
  `keys` and kin, the registry's one classification of builtins that
  read a bound entity's live state (any key; a render-only call like
  `toString(n)` carries no registry flag and stays outside), a map
  projection's `.key` and `.*` items on
  a variable base, and the node-copy value of a whole-map `SET`
  (`SET h = n`, `SET h += n`: every property of `n`), anywhere in the
  clause's expressions — payload maps and `WHERE`s of its own patterns
  included. A `SET`/`REMOVE` item's own target is a write
  **location**, not an observation, and is exempt by node identity;
- a **property write** is a `SET var.key = …` / `REMOVE var.key`
  target (a dynamic `SET var[key]` writes any key of `var`), a
  whole-map `SET var = …` / `SET var += …` (any key — the map's keys
  may be dynamic), a `CREATE`/`MERGE` pattern payload's literal map
  keys on its anchor variable (a parameter map: any key), and a
  `MERGE`'s `ON CREATE`/`ON MATCH` `SET` items.

A read and a write of one `(var, key)` at **different** clause
slots — in either direction, same variable, the keys equal or either
side the any-key form — takes the per-row path: a *later* slot reading
a location an earlier slot wrote observes, on the pass, every row's
write (later rows' included) where Neo4j's nested loop gives row *j*
the earlier rows' and its own; a *later* slot **writing** a location an
earlier slot read leaves that read, on the pass, missing every row's
write where Neo4j's row *j* sees rows < *j*'s. A read and a write at
the **same** slot stay coincident (the within-clause rule: the operator
evaluates and writes per row on both paths, pinned by the
single-clause control above and ADR-0669's `MERGE` tests), so the
RHS of `SET g.v = coalesce(g.v, 0) + i` reading the very property it
writes excludes nothing. `DELETE` and label writes carry no property
evidence: the deleted-entity divergences (a node read or written
after an earlier row deleted it) are a separate finding family with
their own error contract, not a property-read-after-write. Function
renders of a node (`toString(n)`) stay outside the fold: only the
enumerable structural shapes above are evidence, and a residual shape
differential testing finds files its own finding — the process that
found this one.

Everything else about the admission is unchanged (ADR-0669, ADR-0748):
a single flat non-projecting part, no `WITH`, no schema/admin DDL, no
procedure call; the structural evidence legs (a `MATCH`/`MERGE`
verdict read, a graph-reading expression) keep their spans and their
own rules. Batch boundaries, per-batch commits, rollback, `ON ERROR`
and `REPORT STATUS` (ADR-0210) are untouched — both producers already
run inside the same per-batch attempt.

## Alternatives considered

- **Variable-level evidence** (any property of the same variable,
  keys ignored) — rejected: `SET g.v = 1 SET g.w = g.name` reads a
  property nothing writes and converges on the pass; the key-level
  form keeps such bodies batched. Both classify the measured
  divergence correctly; the finer grain is strictly more of the pass
  kept, at no correctness cost.
- **Every property read non-coincident, even same-slot** (the
  graph-reading-expression treatment) — rejected: the single-clause
  control is measured coincident on the pass (`v = 6`, both engines);
  the batch crossing evaluates a mutating clause's *graph-reading*
  expressions for the whole batch before its writes land, but its
  property reads on bound variables evaluate per row inside the
  operator — two different mechanisms, two different rules.
- **Extend to `DELETE` and label writes** — rejected as this ADR's
  scope: a read of a deleted node has its own Neo4j error contract
  (`EntityNotFound`, snapshot staleness) that neither producer in
  Relate renders today; folding it in would change behavior this ADR
  does not measure. The property rule is the shape the measured
  divergence names.

## Consequences

- The measured body answers `{v: 6, w: "136"}` at every batch size —
  Neo4j's answer, and Relate's own plain-`CALL` answer; the
  per-row path is the same machinery, so the statement no longer
  contradicts itself between the two spellings.
- Write-only bulk loads (`CALL (row) { CREATE … }`, the lone `MERGE`
  upsert, the scope-clause bulk delete) and bodies whose later clauses
  read no earlier-written property keep the batch pass — pinned by the
  existing plan-strategy detail tables, which gain the new per-row
  rows (the two-`SET` body, a `CREATE` payload reading an
  earlier-written property) and the new batch-pass rows (the
  single-clause `SET` control, two `SET`s on independent properties).
- No workload the gates measure carries an `IN TRANSACTIONS` body: the
  graph-benchmark-ldbc 30-query latency suite and the fraud/identity
  baseline loadtests hold none, so the perf-det work counts and the
  baseline envelopes are untouched.
- The nested-evaluation budget: a body newly on the per-row path ticks
  per row again (ADR-0395's rule, ADR-0748's consequence), with no
  `OF n ROWS` relief on the tick count — same consequence ADR-0748
  recorded for mixed bodies.

## Later references

[ADR-1067](./1067-in-transactions-deleted-node-write-per-row-and-committed-refusal.md)
takes the family this ADR excluded: `DELETE` targets and the write
shapes that must load their target's entity (a label item, a `CREATE`
relationship's endpoints) became their own evidence kinds in the same
walk, crossing property reads at variable grain, and a write
resolving to an entity an earlier committed batch deleted refuses
with the `EntityNotFound` class instead of no-oping. The
`SET`-of-a-constant-beside-a-delete control this ADR's measurement
rests on keeps the batch pass.
