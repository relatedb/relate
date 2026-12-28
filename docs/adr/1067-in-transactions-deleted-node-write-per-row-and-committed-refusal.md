---
type: adr
area: engine
claim: 90365f9e28b3a76d5c43c344eb91b1accefa816a
date: 2026-12-28
deciders: Relate maintainers
name: 1067-in-transactions-deleted-node-write-per-row-and-committed-refusal
status: accepted
tags:
  - executor
  - semantics
  - transactions
title: CALL { … } IN TRANSACTIONS — a write to a node an earlier row deleted fails (delete-crossing bodies run per row; committed deletions refuse)
REFERENCES:
  - "[[adr/0210-call-in-transactions-batching]]"
  - "[[adr/0669-in-transactions-batch-pass]]"
  - "[[adr/0748-in-transactions-mixed-bodies-run-per-row]]"
  - "[[adr/1066-in-transactions-property-read-after-write-per-row]]"
---

# 1067: CALL { … } IN TRANSACTIONS — a write to a node an earlier row deleted fails (delete-crossing bodies run per row; committed deletions refuse)

## Context

ADR-1066 named this family and left it outside: `DELETE` and label
writes carry no property evidence, because the deleted-entity
divergences have their own error contract. Differential testing
(Relate 1.7.0 vs Neo4j 2027.01) measured that contract's three shapes — a write that needs a node an earlier `CALL { … } IN
TRANSACTIONS` row deleted succeeds in Relate where Neo4j raises
`EntityNotFound`, and both engines raise the same shapes without `IN
TRANSACTIONS`:

```cypher
MATCH (n1:Movie)
UNWIND [1, 2] AS u
CALL (n1) {
  CREATE (n1)-[:SEQUEL_OF]->(n1)
  DETACH DELETE n1
} IN TRANSACTIONS OF 1000 ROWS
RETURN count(*) AS c
```

Relate answers `c = 2` (both rows' `CREATE`s run on the batch pass
before any row's `DELETE`), Neo4j raises: its nested loop finishes row
1 — including the delete — before row 2's `CREATE` loads the node. The
same ordering hole answers `SET n.name = n.name` beside a `DETACH
DELETE` (`c = 2` where Neo4j raises on row 2's read), and the same
batch at `OF 1 ROWS` turns the deletion into a *committed* one: a
later batch's `SET a:X`, `SET a.p = 1`, `REMOVE a:L` and `REMOVE a.k`
on that node silently no-op'd in Relate (the label resolver checked
only the current batch's scratch; the property resolver checked
nothing), where Neo4j — a new transaction that cannot load the node at
all — raises. After the arm, the outer statement inherits the hole:
`CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS … REMOVE n1:Genre`
returned `[]` where Neo4j raises. A `CREATE` of a relationship already
refused both states through the endpoint existence check, which is
why only the label, property and remove arms measured silent.

The measured control is the boundary: `SET n1.released = 1` (a
constant) beside `DETACH DELETE n1` in one batch **agrees** — a
property write on a node the same batch deleted is a no-op in both
engines, so the pass's clause-by-clause crossing is unobservable and
the body must keep the pass.

## Decision

Two legs, one contract: the same-batch parity leg and the
committed-deletion refusal leg.

**Delete evidence in the one walk.** The shared `clause_evidence`
fold (ADR-0748, ADR-1066) gains entity evidence at variable grain:

- a clause's **deletes** are every variable anywhere inside its
  `DELETE`/`DETACH DELETE` target subtrees — a plain `DELETE n` names
  `n`, and a computed target (`coalesce(a, r)`, a list, a
  comprehension) names every variable it may resolve through. The
  sweep is total, never a shape list: overcounting only forgoes the
  pass (per row is the reference semantics the per-row path already
  runs), while undercounting would leave a divergence;
- a clause's **hard writes** are the variables whose entity a write
  shape must load: the variables a label `SET`/`REMOVE` item's target
  subtree names, and a `CREATE` pattern's **named node positions** —
  both swept through the same canonical variable collector as the
  deletes (every variable the subtree names; overcounting only
  forgoes the pass, per row being the reference semantics), so one
  sweep policy covers both halves and no data-shape special case
  splits a lone named node from a relationship endpoint.

A delete of `v` at clause slot *j* and a **raising touch** of `v` at
a different slot *k* — in either direction — takes the per-row path.
A raising touch is a hard write of `v`, or a property read of `v`
(any key — the ADR-1066 walk's read half, a whole-node read included).
A property *write* is not a raising touch: the measured control pins
it coincident. Same-slot stays coincident under the within-clause
rule, nested bodies' evidence landing on their host's slot as before.

**The committed-deletion write refusal.** A write target that
resolves to an entity an earlier committed batch deleted refuses with
the `DeletedEntityAccess` token (`Error::deleted_entity_access`) —
Neo4j's `EntityNotFound` class, the same token the same-batch label
guard and the deleted reads answer. The label arms' one target
resolver (`resolve_label_target`) gains the committed arm beside its
batch-scratch arm, and the property family's one shared target
resolver (`resolve_entity` — `SET x.p`, the map forms, `REMOVE x.k`)
refuses a committed-deleted node or relationship. The batch-deleted
property write keeps its lenient no-op (the control); the
batch-deleted label write keeps its existing refusal; a `CREATE`
relationship's endpoints keep refusing through the overlay's existence
check (`ExecGraph::create_rel`) that already covers both states — its
Cypher execution error joins the `EntityNotFound` class live answers for
an unloadable endpoint, while `Graph` / `Database::apply_replicated`'s
replication preflight keeps its documented `Error::Semantic` contract.
Target resolution refuses *before* the
item's payload evaluates, so the refusal is the statement's answer
whichever side the row touched the node from.

At `OF 1 ROWS` the two legs meet the reference exactly: a one-row
batch's clause pass *is* the nested loop, so the refusal alone
answers the cross-batch shapes, and the outer statement after the arm
answers through the same refusal.

Everything else about the admission is unchanged (ADR-0669, ADR-0748,
ADR-1066): a lone delete body (`CALL (n) { DETACH DELETE n }`, the
scope-clause bulk delete) has no second slot and keeps the pass;
write-only bulk loads and same-slot bodies keep theirs; batch
boundaries, per-batch commits, rollback, `ON ERROR` and `REPORT
STATUS` are untouched.

## Alternatives considered

- **Fold deletes into the property rule as any-key writes** —
  rejected: the measured control would then interleave needlessly (a
  same-batch-deleted property write no-ops on both paths, so the
  crossing is unobservable), and a delete is not a property write —
  it is its own evidence kind with its own touch vocabulary (labels,
  endpoints), which the property location shape cannot express.
- **Refuse batch-deleted property writes too, uniformly** — rejected:
  both engines no-op the same-batch shape (the control). Only the
  committed state refuses, because a committed deletion makes the
  entity unloadable for the new batch's transaction — a same-batch
  deletion is tracked state the write can see and skip.
- **Refuse a later batch's re-`DELETE` of a committed-deleted entity**
  — rejected as this ADR's scope: the engine's committed-deletion read
  corpus pins the cross-batch re-delete as a silent no-op (its
  empty-read scenarios re-delete the same node in every batch), the
  reference behavior for it is unmeasured, and a divergence there is
  its own finding.
- **Single-node `CREATE` patterns as hard writes** (`CREATE (bound)
  {…}` on a deleted node) and **`MERGE`/map-copy sources on committed
  deletions** (`SET h = n` reading a committed-deleted `n`'s snapshot)
  — the endpoint-only grain was considered and widened in review: a
  named lone node's write is the same must-load family live answers
  for, so every named `CREATE` node position is a hard write and only
  the *behavior* of a lone-node write on a deleted node (a silent
  no-op against live's unmeasured answer) stays an unmeasured
  residual. `MERGE` and map-copy sources stay outside for the same
  measured-shape reason. Residual shapes file their own findings, the
  process that found this one (ADR-1066's rule).

## Consequences

- The three measured shapes answer Neo4j's `EntityNotFound` family:
  the same-batch bodies through the per-row path's existing refusals
  (the deleted read, the label guard, the endpoint check), the
  cross-batch bodies and the outer statement through the new
  committed-deletion refusal.
- The pass keeps every body it took except the delete-crossing ones:
  the lone delete, the SET-constant-then-delete control, delete-only
  bodies, the bulk loads — pinned by the strategy-detail tables,
  which gain the new per-row rows (a `CREATE`-relationship endpoint
  beside a delete, a property read beside a delete) and the new
  pass rows (a constant property write beside a delete, a property
  write on an independent variable beside a delete).
- A body newly on the per-row path ticks the nested-evaluation budget
  per row again (ADR-0395's rule, ADR-0748's consequence), with no
  `OF n ROWS` relief on the tick count.
- No workload the gates measure carries such a body — the same
  consequence ADR-1066 recorded: the latency suite and the baseline
  envelopes hold no `IN TRANSACTIONS` body, so the perf-det work
  counts are untouched.
