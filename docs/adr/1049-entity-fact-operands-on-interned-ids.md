---
type: adr
area: engine
claim: 54b86d0061a2d3afeea1c574beb739e26b936d48
date: 2026-12-25
deciders: Relate maintainers
name: 1049-entity-fact-operands-on-interned-ids
status: accepted
tags:
  - perf
  - executor
  - memory
title: Entity-fact operands read interned ids by entity id and key aggregates on ids
REFERENCES:
  - "[[adr/0730-morsel-aggregate-sink]]"
  - "[[adr/0900-token-dictionaries-and-label-sets]]"
  - "[[adr/1007-remove-triple-payload-and-compact-live-rel]]"
---

# ADR-1049: Entity-fact operands read interned ids by entity id and key aggregates on ids

## Context

Entity-fact functions and predicates (`type(r)`, `r:FOO`, `labels(n)`,
`n:Foo`, `keys(n)`, `keys(r)`) previously required a materialized
`Value::Relationship` or `Value::Node` stub and operated on allocated strings:

- `count(type(r))` and `count(DISTINCT type(r))` fell into `AggSpec::CountExpr`,
  building a `Row` and `Value::Relationship` stub per row, calling `eval()` ->
  `bi_type`, allocating a `Value::String` per row, and hashing strings for
  `DISTINCT`.
- `GROUP BY type(r)` (`MATCH ()-[r]->() RETURN type(r), count(*)`) was not
  classified by `morsel_agg`'s `KeySpec` at all, falling back to the
  row-by-row walker and hashing `Value::String` group keys.
- Meanwhile, `MorselChunk` already carries primitive `NodeId` and `RelId`
  columns, `LiveRel` already stores interned `RelTypeId`
  ([ADR-1007](./1007-remove-triple-payload-and-compact-live-rel.md)), and
  `LiveNode` already stores interned `LabelSetId`
  ([ADR-0900](./0900-token-dictionaries-and-label-sets.md)).

## Decision

1. **No new `Value` variant ("ids inside, text at the edge").**
   Rather than introducing a `Value::RelType(RelTypeId)` or `Value::LabelSet`
   variant across every client surface, entity-fact operands over pattern-bound
   entities compile into typed executor operands that read interned ids
   directly from the store by entity id (`RelTypeId`, `LabelSetId`,
   `PropKeyId`) in batched morsel passes. Strings are materialized once per
   output group or output row at the sink from the interner's shared
   `Arc<str>`.

2. **Batched id reads under one guard per morsel.**
   `Graph::rel_type_ids_batch` takes one `rels` read guard per morsel chunk
   and fills `Option<RelTypeId>` directly from each visible `LiveRel::type_id`
   without building `Value::Relationship` or touching strings.

3. **Id-keyed aggregation and distinct sets in `morsel_agg`.**
   - `KeySpec::RelType(slot)` classifies `type(r)` on a chain-bound
     relationship variable (when no write overlay is active, preserving
     `EntityAccess::DeletedInBatch` and uninterned batch-created types on
     write-overlay paths).
   - `SinkStorage::SingleRelType` keys `IdMap<Option<RelTypeId>, Vec<AggAccum>>`
     on the 32-bit `RelTypeId`, merges across parallel workers in
     `morsel_agg_parallel`, and resolves `Value::String(graph.rel_type_name(tid))`
     once per distinct group in `finish`.
   - `AggSpec::CountRelType { slot, distinct }` counts non-null `RelTypeId`s
     directly (`distinct: false`, parallel-mergeable) or deduplicates in
     `AggAccum::CountDistinctRelType(HashSet<RelTypeId>)` (`distinct: true`),
     never building a `Row`, `Value::Relationship`, or `Value::String`.

4. **Incremental rollout in focused slices.**
   - **Slice 1 (this change):** `type(r)` batched `RelTypeId` reads,
     `KeySpec::RelType`, `SinkStorage::SingleRelType`, and
     `AggSpec::CountRelType` (`count(type(r))`, `count(DISTINCT type(r))`,
     `GROUP BY type(r)`).
   - **Slice 2:** `r:FOO` / `n:Foo` on interned ids and `WHERE r:FOO` folding
     into `RelPattern` with `PROFILE` plan-shape assertions.
   - **Slice 3:** `labels(n)` by `LabelSetId` + id-keyed `GROUP BY labels(n)`.
   - **Slice 4:** `keys(n)` / `keys(r)` on `PropKeyId`.

## Alternatives considered

- **Add `Value::RelType(RelTypeId)` to `relate_core::Value`.** Rejected:
  touches ~2,000 `Value::String` match sites across every surface and leaks
  statement-local interned ids into the value model.
- **Change `Relationship::rel_type` from `String` to `Arc<str>` only.**
  Rejected: still requires building `Value::Relationship` per row and hashing
  text in `DISTINCT` / `GROUP BY`.

## Consequences

- `count(type(r))`, `count(DISTINCT type(r))`, and `GROUP BY type(r)` execute
  inside `morsel_agg` on primitive `RelId` -> `RelTypeId` batches with zero
  per-row entity or string allocation, and `GROUP BY type(r)` /
  `count(type(r))` participate in parallel morsel aggregation.
- Write-overlay queries fall back cleanly to the existing `EntityAccess` path,
  preserving transaction-deleted relationship `type(r)` semantics.
