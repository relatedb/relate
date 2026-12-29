---
type: adr
area: engine
claim: e03bf46cef67026d7736c2fdc7074ceb2076ced6
date: 2026-12-28
deciders: Relate maintainers
name: 1065-vortex-row-group-property-base-tier
status: proposed
tags:
  - checkpoint
  - memory
  - parquet
  - storage
title: "Vortex row-group property store: a parquet-wide checkpoint's promoted node columns load into row-group chunks behind the PropStore seam"
REFERENCES:
  - "[[adr/0022-id-window-checkpoint-shards]]"
  - "[[adr/0033-compact-live-records-typed-csr]]"
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0534-wide-column-parquet-shards]]"
  - "[[adr/0553-wide-columns-are-the-parquet-checkpoint-format]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0665-vortex-columnar-property-store]]"
  - "[[adr/0703-vortex-store-preview-gate]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0726-batched-propstore-and-morsel-bytecode]]"
  - "[[adr/0909-packed-row-property-records]]"
  - "[[adr/0996-one-limits-table-is-the-single-source-of-every-implementation-limit]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1026-64-bit-atomics-come-from-one-relate-core-seam]]"
---

# ADR-1065: Vortex row-group property store: a parquet-wide checkpoint's promoted node columns load into row-group chunks behind the PropStore seam

## Context

[ADR-0665](./0665-vortex-columnar-property-store.md) asked whether the
checkpoint file and the in-memory property store can be the same object.
The store it shipped, gated by
[ADR-0703](./0703-vortex-store-preview-gate.md), answers a smaller
question: it is built from the live graph after open, reads nothing from
the checkpoint, seals a second copy of the promoted columns beside the
compact records ([ADR-0033](./0033-compact-live-records-typed-csr.md)),
keeps one whole-column decoded cache per touched key, has no row groups,
rescans a column for `count`/`min`/`max`, and charges nothing to the
[ADR-0042](./0042-graph-memory-limit.md) counter. On a large dataset it
holds roughly twice the property memory of the compact records alone, so
it cannot be adopted whatever it measures on latency.

The checkpoint is already columnar and row-grouped. The parquet-wide node
parts ([ADR-0022](./0022-id-window-checkpoint-shards.md),
[ADR-0534](./0534-wide-column-parquet-shards.md),
[ADR-0553](./0553-wide-columns-are-the-parquet-checkpoint-format.md))
are immutable id-window files with 1024-row Parquet row groups, a
strictly ascending `id` column (gaps allowed — the row index is not the
node id), a reserved label-list column, a bounded set of promoted
`p_<key>` columns (Boolean, Int64, Float64, Utf8; null = absent) and a
tagged-JSON residual for every unpromoted key.

Vortex supplies the column-store half. Its writer emits chunked layouts
with per-chunk zone maps; `with_row_block_size(G)` fixes the chunk size
instead of the default byte-target coalescing, and a scan reads a chunk
or an addressed row range without materializing the file. The supported
ingest path is Parquet reader → Arrow `RecordBatch` →
`from_arrow_record_batch` → write strategy; there is no official Parquet
loader crate.

Finally, every operator already reads properties through the batch-first
[`PropStore`](./0726-batched-propstore-and-morsel-bytecode.md) seam, and
every predicate and projection already speaks `NodeBytecode`
([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)).

## Decision

The Vortex store becomes the row-group base tier for a parquet-wide
checkpoint's promoted node columns: loaded from the checkpoint shards,
organized in row groups, charged to the memory counter, and the one
holder of those properties while it is attached. It stays opt-in
([ADR-0703](./0703-vortex-store-preview-gate.md)) until the gates below
are met; adoption is a later decision.

1. **Layout: one Vortex file per parquet-wide node part, one chunk per
   row group per column.** A part is sealed with `G = 8192` rows as the
   row block size and the default byte-target coalescing off, so the
   file's zone maps prune at row-group granularity instead of the
   writer's ~64k-row blocks (the same data costs about 2.5% more file
   bytes at `G = 8192` than with the default writer). The schema is the
   `id` column, the reserved label list, and one nullable column per
   promoted key; a key may be a typed column in one part and residual in
   another, so `carries` is answered per (part, key), never globally.
   The engine keeps only each group's id range and row count — a node id
   locates its part, then its row group, then its row by offset (a dense
   group) or by binary search of the group's cached id list (a gapped
   one). There is no dense `row == node id` layout, and no second
   statistics store: zone maps are Vortex's own min, max and null count,
   read from the file without decoding column data.

2. **Loader: the parts stream straight into row-group chunks, and the
   compact record is built residual in the same pass.** A new
   `GraphImport::import_node_part` hook hands one part's decoded Arrow
   column batches — `id` first, the label list second, then one nullable
   column per promoted key — to the store, which converts each batch
   with the Vortex Arrow bridge and seals the part's file. The batches
   are pulled as the loader decodes the part's row groups on the load
   pool, so one wave is retained, never the whole part. The same pass
   installs the compact record without the promoted keys
   (`load_checkpoint_nodes_residual`): the store is their one copy and
   no reader ever sees a promoted key in both tiers. Three things stay
   compact because the store cannot hold them: the residual tagged-JSON
   keys, a vector column (no store-side promoted kind), and a promoted
   key whose name is reserved (`id`, or the label-list column). A store
   with no parquet-wide node part (memory, JSON, legacy) has nothing to
   import and attaches no tier; relationships are unchanged.

3. **The store is one more `PropStore` implementation, not a new read
   boundary.** Point reads, batched row reads, typed columns, the label
   list, the pushed predicate, the pushed fold, and the equality seek all
   answer through the existing seam methods
   ([ADR-0726](./0726-batched-propstore-and-morsel-bytecode.md)); no
   operator, ladder or plan node is added, and every method declines
   (`Ok(false)` / `Ok(None)`) to the executor's own path when the store
   cannot answer. Row reads never scan per row: a batched read groups the
   ids by row group and reads each touched group's chunk once, only the
   requested cells; an ascending run of point reads continues inside the
   previous read's decoded group (one decode per touched group); and each
   single-column projection is bound and optimized once per part and
   reused. A cold point or whole-node read decodes the addressed row
   straight from the compressed block's serialized leaf instead of
   building a scan.

4. **Decoded group columns live in one byte-bounded, charged cache.**
   The source decodes a requested key's typed group column once, keeps it
   in a shared cache bounded by a fixed byte budget, and charges every
   growth to the memory counter; a key that is Int-promoted in one part
   and residual in a second is answered per part. A statistics-seeded
   zone keeps only the bounds a statistic proves exact — the writer's
   Int and Bool bounds are the values themselves, while a Float bound
   ignores NaN and a string bound is truncated at a byte bound (the
   limits table's `zone-statistic-string-bytes` row, ADR-0996), so both
   kinds' bounds are dropped rather than trusted as proofs.

5. **Pruning is one abstract evaluation of the existing program, and
   pushdown is the same kernel over encoded columns.** Before any decode,
   each row group's zone map is evaluated against the compiled
   `NodeBytecode` ([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)):
   a group no row can match is pruned whole, a group every row matches
   needs no decode, and only a mixed group decodes — so inline versus
   clause `WHERE`, `OR`/`NOT`, mirrored comparisons, two-property
   predicates and `$param` versus literal land on the same decision by
   construction. When a mixed group must be decided, the predicate runs
   over the decoded group columns through the same comparison kernels
   (a per-row mask), never a second expression grammar; a single
   `=`/`IN` leaf over a carried column also answers as an ascending,
   de-duplicated id seek bounded by the caller's cap. Anything the
   kernels do not answer — an unsupported operation, a key the store
   does not carry, a row it does not serve — declines the whole batch.

6. **A snapshot and a delta overlay carry MVCC.** The source answers one
   immutable snapshot stamped with the checkpoint's commit timestamp: a
   read below it declines, and every read at or after it sees the same
   base. A commit's changed rows feed the store's delta overlay at
   publication close, before the new timestamp is visible; the overlay is
   the only mutable state and a row it holds answers from it. An
   uncommitted write overlay stands every pushdown down (a pushed
   predicate or fold over committed columns would read stale cells), and
   an aborted write never reaches the delta.

7. **Residual keys and every other read stay where they are.** Unpromoted
   keys remain packed compact records
   ([ADR-0909](./0909-packed-row-property-records.md)); a whole-node read
   merges the store's carried columns over the compact residual. Expand,
   `ExpandInto`, hash joins and the morsel pipeline move ids, not
   properties, and reach properties only through the seam's batched read.

8. **The A/B lane is one paired harness, and it reports, never gates.**
   `scripts/vortex-ab.sh` builds the release CLI with the feature,
   generates or reuses a parquet-wide checkpoint, and alternates the
   store-on arm with the store-off arm over a fresh copy per run,
   reporting each probe's p50 ratio against its bar — 1.10x store-on over
   store-off per read class, 1.30x plus an absolute per-statement delta
   for a scattered cold single-id read — and a `--against-main` arm
   compares this branch's store-off CLI with `origin/main` at 1.05x. A
   ratio past its bar prints `slow` and never fails the run (the sqlite
   gate's reporting rule); the run fails only on what it cannot read back.
   The probes check their own answers outside the timed loop.

9. **Memory is accounted, and PROFILE names the engagement.** The
   store's retained bytes — the sealed files' compressed chunks and every
   bounded decode cache and the delta — are what the counter charges
   ([ADR-0042](./0042-graph-memory-limit.md)): the retained size is the
   store's `retained_bytes`, its growth is drained once per batch into an
   engine-level charge on the statement's ledger — it raises the
   statement's peak and pool reservation and enters no clause's
   per-operator peak, because a decoded group outlives the clause that
   first touched it. The statement's store working set and the clause
   counters (`filter_pushed`, `fold_pushed`, `zone_pruned`,
   `decoded_groups`) are per-store counters reported as the PROFILE
   snapshot delta, so parallel workers' pushed folds count on the clause
   that ran them.

### Import validation and allocation bounds

The loader hook fails closed on any shape the wide format cannot produce.
`RowGroupTable::from_arrow_batches` requires the first field to be the
int64 `id` column and every other field to be either a promoted Arrow
type or the one `List<Utf8>` label list — a second label list, a repeated
column name, any other Arrow type, a batch whose schema disagrees with the
part's, ids that are not strictly ascending across the batches, a row
count that disagrees with the ids, or a zero-row group is a typed storage
error, never a silent drop. A key the store cannot hold (a vector column,
a reserved name) never becomes a store column at all (point 2).

Allocations are bounded before they can grow: a part is sealed in fixed
`G`-row groups, a part's promoted columns are capped by the wide format's
column ceiling and key-byte limits, and the decoded-group cache is one
fixed byte budget. The Vortex bytes the reads decode are the store's own
seal of those bounded Arrow batches — built in memory at load, never read
back from an untrusted file — so no read path decodes a block sized by an
attacker, and the checkpoint's Parquet decode stays under the loader's
existing admission and transient-lease accounting.

## Why this is not a new specialisation

The store adds no executor rung, no second predicate compiler and no
second accumulator. Its pushdowns are the operators' existing inputs —
the compiled `NodeBytecode` and the planned `PushedAgg` seats — answered
by a storage-side implementation, and every decline returns to the same
general path the compact records take. The specialisation is declared
and switchable per
[ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md):

- the `vortex-store` preview row ([ADR-0703](./0703-vortex-store-preview-gate.md))
  and the `OpenOptions.vortex_store` field select it at `Database::open`,
  and a build without the cargo feature fails the open closed naming the
  feature; while it is off nothing changes, because nothing else can ask
  for the store;
- `relate/relate/tests/vortex_store_parity.rs` is the differential
  proof: every covered shape answers store-on exactly as store-off over
  duplicate, unsorted and missing ids, over a committed delta and an
  uncommitted write overlay, and after WAL and checkpoint reopen.

## Alternatives considered

- **Keep the add-on (a second copy built from the live graph).**
  Rejected: it doubles property memory and cannot replace the compact
  records.
- **Compute zone statistics in the engine only.** Rejected: Vortex writes
  and prunes with its own; a second statistics store would be parallel
  state. Engine metadata is limited to the group id ranges.
- **Adopt a Parquet reader built on Vortex layouts.** Not now: it reads
  arbitrary Parquet, not the id-window shape with the engine's promotion
  rules; the loader's hook takes Arrow batches either way, so a later
  swap costs the store nothing.
- **A dense `row == node id` layout.** Rejected: the checkpoint allows id
  gaps, and a dense layout would refuse sparse id spaces or charge
  O(id space).
- **One whole-column decoded cache per key** (what the shipped add-on
  did). Rejected: it keeps a decoded column resident per touched key and
  doubles property memory; the cache here is per (part, key, group) and
  byte-bounded.
- **New `PropStore` arms or a second read trait per query shape.**
  Rejected: each is a bespoke rung re-implementing a predicate or
  aggregate for one backend. The store implements the existing seam and
  declines everything else.
- **A separate set of storage-specific physical operators.** Rejected:
  the executor has no physical-plan layer to switch them in, and a
  parallel operator set duplicates predicate and aggregate semantics.

## Consequences

- Restore of a parquet-wide store builds the base tier without
  materializing promoted property rows, and the compact records no
  longer hold the promoted keys.
- The `GraphImport` surface gains the column-batch hook; it is
  engine-internal, hidden from the public surface. `relate-storage`,
  `relate-engine-api` and `relate-executor` gain optional `vortex` and
  `arrow` dependencies behind the `vortex-store` feature only.
- While the store is opt-in every restore, index, mutation and checkpoint
  test suite runs both ways; the parity binary covers the read and
  aggregate shapes.
- Open, measured residuals on the opted-in path: a bare label count scan
  is slower than the compact scan at large node counts; `sum` over an
  expression operand and float `sum`/`avg` decline to the decoded fold;
  and the paired A/B lane's per-class bars are not all met yet (a
  scattered cold single read and the low-cardinality predicate shapes are
  the widest). None of these is enabled by default, and none changes an
  answer. A grouped scan's key that reads one carried property column —
  the bare key or its literal `substring` slice — is answered from that
  column once per batch, so it is no longer a per-row residual: the key
  issues no per-row point read and builds no per-row property value, and
  a grouped row count lands through the lane's own accumulators.
- The store must not be adopted (its preview row removed, its compact
  fallback relied on) until the paired lane meets its bars across the
  read classes on the baseline environment
  ([ADR-0245](./0245-query-latency-baseline-environment-and-gate.md)).
