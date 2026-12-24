---
type: adr
area: cypher
claim: a9b23f8c8d06ec270ec914234c2d4ca2a013a7ac
date: 2026-12-24
deciders: the maintainers
name: 1042-value-with-call-in-transactions
status: accepted
tags:
  - dialect
  - transactions
title: VALUE definitions compose with CALL IN TRANSACTIONS, and node-label reads answer from the live store
REFERENCES:
  - "[[adr/0170-shared-value-payloads]]"
  - "[[adr/0210-call-in-transactions-batching]]"
  - "[[adr/0660-clause-consumer-batch-stream-contract]]"
  - "[[adr/0811-gql-value-definitions]]"
---

# 1042: VALUE definitions compose with CALL IN TRANSACTIONS, and node-label reads answer from the live store

## Context

[ADR-0811](./0811-gql-value-definitions.md) shipped `VALUE` with a
composition boundary: a block carrying definitions admits no
`CALL { … } IN TRANSACTIONS` directly. That was conservative —
definitions are scope constants evaluated at block entry, before any
clause runs, read by a later clause the way parameters are read, and
nothing in the batching contract
([ADR-0210](./0210-call-in-transactions-batching.md)) depends on the
block being definition-free.

Separately, node-label reads answered from the bound value's own
snapshot: after `CALL (a) { SET a:Marked }` — plain or batched —
`a.prop` and `RETURN a` saw the write, while `labels(a)` and `a:Marked`
read the outer row's cached label list, stale until a later refresh
sweep.

## Decision

- A statement block carrying `VALUE` definitions admits
  `CALL { … } IN TRANSACTIONS` directly — top level, a `NEXT` stage, a
  `WHEN` arm, a braced `UNION` arm. Stage-level definitions evaluate
  once at block entry, ahead of the batched call, so an initializer
  never observes the body's writes; a definition inside the call body
  evaluates per scope entry as before. The deprecated importing-`WITH`
  subquery call stays refused beside `VALUE` from either side; the
  nested-call ban (a batched call inside any `CALL { … }` body's own
  clause tree, a plain body's `WHEN`/`ELSE` arms exempt) is unchanged.
- One live-node-labels read, shared by `labels()` and the label
  predicates: the deleted-entity policy every payload reader shares
  applies first (a deletion in the current batch refuses, a committed
  deletion reads empty), then the store's entry for the node's id when
  a write overlay is attached, with the value's own labels answering for
  a virtual entity's synthesized id and a real id with no store entry
  refused as a broken payload (matching `properties()` and `keys()`).
  Without an overlay the value's own labels answer unchanged, at no cost.
- The writing `CALL` forms refresh the rows they hand downstream — each
  batch's output rows inside the batch attempt, before the commit, and
  the materializing plain form's output after the feed is spent — the
  write-arm refresh `FOREACH` and the conditionals already run
  ([ADR-0170](./0170-shared-value-payloads.md)), so carried entity
  values, and deletions as tombstones, match the store the live read
  consults.

## Alternatives considered

- **Keep the boundary.** Rejected: the refused compositions have
  coherent semantics, and the refusal blocks batched writes.
- **Refresh rows only, no live label read.** Rejected: a refreshed row
  fixes the value a row carries, not the read itself — a node reached
  through a container or a clause the sweep cannot see still answers
  stale, so the read must consult the store.
- **Reuse the property readers' map policy.** Rejected: the label set is
  not a map read, and the predicate wants the labels alone.

## Consequences

- `VALUE` beside `CALL { … } IN TRANSACTIONS` plans and runs: bindings
  cross the batch boundary as imports, `REPORT STATUS` composes, and a
  definition inside the body observes earlier batches' committed writes.
- `labels()` and a label predicate on a node the current batch deleted
  refuse with the shared deleted-entity error; on a committed deletion
  they read empty and false, matching the other payload readers.
- A label predicate on a write-carrying statement pays one store lookup
  per evaluation; pattern-level label filters are unaffected — they
  already read the store directly.
