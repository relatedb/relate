# Vortex property store: approach log and holistic assessment

Status: written 2026-12-30 for an architecture review of the approach, not
of one diff. Branch `feat/vortex-prop-store-spine`; governing ADR-1065
(`proposed`); opt-in only (`vortex-store` feature, `RELATE_PREVIEW=vortex-store`,
`--vortex-store`, `OpenOptions::vortex_store`).

How to read the evidence: numbers marked **CI** come from the
`vortex-ab` lane on a hosted `ubuntu-latest` runner (200000 nodes, 25 row
groups, 7 runs per arm, paired store-on vs store-off). Numbers marked
**lab** come from the round-1 lab on a shared, noisy box (load 5 to 100) and
carry that caveat. Statements about other engines are from general
knowledge, not re-verified in this session; they are marked as such.

## 1. The short answer

A column store is not hard to integrate into an engine built around one.
It is hard to integrate under an executor whose unit of work is a row of
boxed `Value`s, as a replacement for a resident, directly addressable
per-node record that is already fast, and while holding every access class
(single-cell point read to full scan) to 1.1x of that record path.

Where the store reads whole columns or whole row groups (scans, filters,
folds, group-bys, zone pruning, footprint) it has won or can win. Where the
engine asks for a handful of cells (point reads, small IN-lists, whole-node
reads) the store pays a fixed chain of gates, a chunk locate and a decode
that the compact record never pays, and the bar as written is unreachable
in that class. After four CI rounds the worst probe went from 6.79x to
1.58x, but 11 probes are still over the bar, store-on peak RSS is not at or
below store-off on 35 of 38 probes, and the string-key group-by is 3.6x on
the Pokec shape (a fix is in flight, section 6).

## 2. Original requirements

Owner requirements (2026-11-30, restated 2026-12-09; memory
`vortex-store-hard-requirements`):

1. Loader: promoted node properties load from the parquet-wide checkpoint
   shards straight into Vortex structures; no live-graph walk.
2. The store **replaces** the compact property records. An add-on is rejected.
3. Row groups in memory; reads decode per row group for N ids by X columns,
   never whole columns; bounded cache.
4. **Hard:** per-column, per-row-group min/max/count metadata collected at
   load and used for row-group skipping, **filter pushdown**, and
   metadata-only aggregates. Prefer Vortex's own zone maps.
5. Efficient, streaming aggregations on the column store; grouped
   aggregations on at least two cores.
6. Peak RSS with the store on is at most peak RSS with it off.
7. Compute on encoded data where Vortex supports it.
8. Experimental, opt-in only; no migration or legacy code.

Perf bars set for the lane: store-on p50 <= 1.1x store-off per probe;
store-off <= 1.05x main; numbers from the CI lane only.

## 3. Ideas and sources

- **Vortex** (`vortex` crate, pinned 0.95.0, 0.99 port behind
  `vortex_store/compat.rs`): chunked layouts, per-chunk zone maps (min, max,
  null count, sum), cascading encodings (dictionary, bit-packed/FastLanes,
  run-end, constant, onpair), `with_row_block_size`, row-index and
  row-range scans, compute kernels on encoded arrays.
- **Round-1 spike** (2026-11-30, `docs/design/vortex/vortex-research-results.md`):
  default writer emits zone maps; `with_filter` pruned 30/31 chunks on a
  sorted range, 28/31 on a clustered string, 0 on random; parquet 39.3 MB
  to Vortex 5.0 MB.
- **Upstream threads that name our failure modes:** vortex#8694 (Probe API:
  encoding-owned repeated random access with density-hinted canonicalization
  caching; prior art cited there: Velox `DecodedVector`, DuckDB
  `UnifiedVectorFormat`), #9551 (vectorized membership masks), #8948
  (indexed layout), #11808 (`with_limit` does not cancel read-ahead). Our
  store-side rule was to shape additions like those proposed APIs.
- **Prior in-repo seams:** ADR-0726 (batch-first `PropStore` seam),
  ADR-0720 (`NodeBytecode` predicate evaluator; zone abstract
  interpretation reuses it), ADR-0534/0553 (parquet-wide shards),
  ADR-0033 (compact records), ADR-0909 (packed row records, proposed),
  ADR-0555 (operators stream rows), ADR-1010 (every specialisation has an
  off switch and a differential test), ADR-1026 (atomic seam).
- **Prior art in other engines** (from general knowledge): HyPer/Umbra Data
  Blocks (compressed immutable blocks with min/max and positional
  statistics, point access through a hot/cold split), DuckDB
  (row groups with zone maps, vectorized executor), Velox, Kuzu (columnar
  node tables, see section 8).

## 4. Timeline

| When | What | Outcome |
|---|---|---|
| 2026-11-22 to 11-23 | Lab round 1: size, kernels, filters, aggregates, seam fit (`docs/design/vortex/*`) | Memory strong (32 to 54% of raw bytes; dictionary strings 20 to 100x), kernels fast on decoded data, per-value probe on compressed arrays 32.7 us/row vs 63 ns/row decoded |
| 2026-11 (#779, #893, #794, #939) | Prototype store shipped: `VortexStore::from_graph`, second copy, whole-column `OnceLock` decode cache, no row groups | Misses the goal: RSS 22 to 37 GB vs 10 to 13 GB without it (pokec run by another agent) |
| 2026-11-30 | Requirements restated; ADR-0665 judged a prototype; plan for replace-model + row groups | New branch `feat/vortex-rowgroup-store`, later the gbuild spine |
| 2026-12-09 | Owner finds filter and aggregate pushdown missing: only zone maps pruned, the executor still compared and folded decoded columns | "Hard requirement missed"; cause was weak acceptance bullets (section 7, RC3) |
| 2026-12-13 | Two architecture reviews: point reads at 1.1x unreachable with the replace model; per-class bar candidate. Compact-record rework (ADR-0909) moves the store-off baseline | Re-measure after it lands |
| 2026-12-2x | gbuild spine: about 40 nodes, 4 CI rounds (table in section 5) | Worst probe 6.79x down to 1.58x; bars still missed |
| 2026-12-29/30 | Read-path redesign chain (design, evidence, memory bound, ctx hoist, string folds, span reads) | In progress |

## 5. What is on the branch and how it performed

Architecture as built (ADR-1065):

- One Vortex file per parquet-wide node part, one chunk per 8192-row group
  per column (`COLUMN_GROUP_ROWS`, `graph/vortex_store.rs:87`). The engine
  keeps only each group's id range and row count; a node id locates part,
  group, row by offset or by binary search of the group's id list
  (`vortex_store/row_group.rs`, `column_source.rs`).
- Loader: `GraphImport::import_node_part` hands decoded Arrow batches to the
  store (`relate-engine-api/src/export.rs:123`,
  `relate-executor/src/query_engine.rs:239`); the same pass installs the
  compact record **without** promoted keys
  (`graph/restore.rs:205`, `load_checkpoint_nodes_residual`). Residual
  tagged-JSON keys, vector columns and reserved names stay compact.
- Read seam: `PropStore` (`graph/prop_store.rs:178`), methods answer or
  decline to the executor's own path. Point, batch, typed column, label
  list, pushed predicate, pushed fold, pushed keyed fold
  (`fold_keyed_column`, `vortex_store.rs:624`, `vortex_store/fold/column_key.rs`).
- Pruning: zone verdicts per group by abstract evaluation of the compiled
  `NodeBytecode` (`vortex_store/row_group/zones.rs`): none, all, or
  mixed; only mixed groups decode. Encoded compare kernels in
  `vortex_store/filter.rs` (`filter_batch`, line 28).
- Reads: one `ReadCtx` per store call (`vortex_store/ctx.rs:39`); cold single
  cells decode the addressed row from the leaf (`row_group/cold_read.rs`);
  retained scalar probes (`RETAINED_PROBES = 8`, `row_group.rs:127`);
  typed-column and leaf caches under one shared budget
  (`COLUMN_DECODE_CACHE_BUDGET = 1 << 23`, `vortex_store.rs:126`,
  `column_source/caches.rs`; test `vortex_store/tests/shared_budget.rs`).
- Lane: `scripts/vortex-ab.sh`, `scripts/vortex-ab-wait4.py`,
  `.github/workflows/vortex-ab.yml` (paired A/B, against-main, Pokec).
- Tests: `relate/relate/tests/vortex_store_parity.rs` plus
  `vortex_store_parity/*` (differential store-on vs store-off, switches off
  and on), `vortex_store/*_tests.rs`, `tests/whole_node_refresh_batch.rs`.
  `testing/relate-vortex-lab` is the round-1 lab.

CI rounds (store-on p50 over store-off, hosted runner):

| Run | Head | Probes over 1.1x | Worst probe |
|---|---|---|---|
| 51874380790 | early spine | 19 | 6.794 |
| 52294682661 | 5e689ccb8 | 11 | 2.463 |
| 52454670117 | 1e23d6bdd | 13 | 1.914 (`whole_node`, after the lane added a string key) |
| 52558731045 | de3e24bc2 | 11 | 1.579 (`batch_read_1000`) |

Run 52558731045 detail: `whole_node` 1.423, `batch_in_100` 1.392,
`batch_in_10` 1.334, `batch_in_1` 1.298, `batch_range` 1.291,
`point_warm` 1.143, `point_clustered` 1.129, `batch_in_1000` 1.121,
`order_asc` 1.109, `point_sequential` 1.108; `point_scattered` 1.155 (inside
its proposed 1.30 class bar). Store-off vs main: `point_scattered` 1.221,
`batch_range` 1.054, `agg_avg_prop` 1.050. Peak RSS store-on <= store-off on
3 of 38 probes (worst +9336 KiB on `group_agg_id`, about +1.8% of ~196 MB).
`agg_count_where` CPU/wall 2.33 (parallel fold works). Pokec synthetic: q3
3.67x, q10 3.58x (string group-by, 2 and 10 distinct values), q9 0.73x (int
key, faster than store-off).

Logical memory (engine accounting, 200000 nodes, test in the read-path
design node): store-off structure 37.75 MB; store-on cold 24.96 MB; hot after
a full string group-by 36.56 MB. The store is below the compact path in both
states (-12.8 MB cold, -1.2 MB hot).

## 6. What worked, what did not, and why

Worked:

- Zone-map pruning at row-group granularity, evaluated through the existing
  `NodeBytecode` so syntactic perturbations land on the same decision.
- Aggregate, filter and keyed-fold pushdown over encoded columns; grouped
  folds on parallel workers (CPU/wall 2.33). Int-key group-by beats store-off
  (Pokec q9 0.73x).
- Logical resident below the compact records after replacing them, and
  dictionary strings at a small fraction of raw bytes (round-1 lab).
- Process side effects that hold regardless of the verdict: the paired CI
  lane with wait4 RSS/CPU, the differential parity suite, the 0.99 compat
  seam (vortex bump PR #2911), fixing a store-off regression against main.

Did not work:

| Attempt | Why it failed |
|---|---|
| Round-1 prototype (second copy, whole-column `OnceLock` decode) | Two copies of the properties and whole-column decode: RSS 2x or worse |
| Per-value reads on compressed arrays | 32.7 us per value cold vs 63 ns decoded; the library is built for scans, not repeated random access |
| Filter/aggregate through decoded `Value` cells (until 12-09) | Pruned groups but still compared and folded per cell; ADR-0720 bytecode ran per row |
| Per-chunk `ExecutionCtx` per read | One Arc allocation and kernel snapshot per touched (chunk, key); fixed by one `ReadCtx` per call |
| Five independent caches each at the 8 MiB budget | Up to 40 MiB decoded resident; measured 11.6 MB; being collapsed under one budget (landed in `rp-memory-bound`) |
| String-key group-by via typed column | Decodes a whole 8192-row `Utf8` column to `Arc<str>` per row, 200000 `Arc<str>` for a 2- or 10-value column: 3.6x. Dictionary-code folds are built (node `rp-string-fold-test-lock`, in review) |
| Whole-node and batch reads | Decode whole 8192-row chunks (the long string key included) to answer a few cells: 1.4x to 1.6x |
| Point reads to 1.1x | Residual is the fixed gate chain (snapshot check, thread-local parts snapshot, group binary search, cursor map, key lookup lock, one scalar extract), not decode or allocation: warm point allocs are 0 |

## 7. Root causes

RC1. **The bar and the baseline do not fit each other.** The baseline is a
resident packed record read straight from a node slot, O(1) with no
decode. Any column-store read pays at least: find part and group, find row,
check the snapshot, pick the chunk, extract a scalar into a `Value`. On
warm clustered point reads the counters show 1 decode over 200 statements
and zero allocations, so the remaining 10 to 15% is that chain. Two
architecture reviews (2026-12-13) reached the same conclusion; it was not
acted on as a requirement change.

RC2. **The column store sits under a row-at-a-time executor.** Operators
pull rows of boxed `Value`; the seam (`PropStore`) returns cells. Every
columnar win needed a new pushdown (filter mask, count under a predicate,
grouped fold, keyed fold, expression fold, string-code fold), each one a
declared specialisation under ADR-1010 with an off switch and a
differential test. That is about 8400 lines under `vortex_store/` and a
large parity suite, and each pushdown covers one query shape.

RC3. **Acceptance drift.** Node acceptance was written weaker than the owner's
hard requirements ("fold covered groups from zones" instead of "filter
pushdown"), reviews graded the bullets, and the gap showed up on
2026-12-09 (memory `grade-against-owner-requirements-not-my-acceptance`).

RC4. **The library's decode granularity and runtime.** Vortex decodes a whole
chunk to give a cell unless a leaf-level path is used; each read needs an
execution context and a session; the 0.93 to 0.99 range changed APIs (hence
the compat seam). Repeated random access is an open upstream design
(#8694), not a shipped API.

RC5. **Measurement instability.** The dev box ran at load 100+, so numbers had
to come from the CI lane. Changing the lane moved the goal posts: adding a
string key to the A/B dataset raised `whole_node` from 1.35 to 1.91 with no
store change (counters 50 to 75 decodes), which cost a design round to
prove it was real and not noise.

RC6. **A moving baseline.** Compact records were reworked (ADR-0909) while
this ran, and the store-off path itself regressed against main at one point
(prefetch overhead), so "store-off <= 1.05x main" needed its own nodes.

RC7. **Two-tier reads.** The replace model keeps residual keys, vectors and
reserved names compact, so every reader dispatches per (part, key), and
every direct reader of compact records had to be found and routed
(`replace-compact-records`).

RC8. **Process cost.** about 40 gbuild nodes, merge-heavy history (37 commits on
the branch, 141 behind main), reviewers failing on small defects (a call
before its definition in the lane script; a racy global switch in a test).
That is a cost of the work-breakdown, not of the idea, but it made the
feature look worse than its engineering state.

## 8. How our setting differs from engines that integrate a column store

(From general knowledge of those systems; verify before quoting.)

- **Column-native executor.** DuckDB, ClickHouse, Velox, DataFusion and Kuzu
  run vectorized operators over column vectors from the start; decoding
  produces a vector consumed by a vector kernel. Ours decodes into `Value`
  cells for a row operator. The cost the others avoid (per-cell boxing and
  per-cell dispatch) is the cost we pay.
- **Baseline is not a scan.** They compare against a row store or a file
  scan. We compare against a resident, packed per-node record with direct
  addressing, and graph query time is dominated by adjacency, with property
  access at about 1 to 3% of the slow LDBC queries (round-1 profile).
- **Point lookups are not their promise.** Analytical column stores serve
  point lookups through a separate index or accept the cost; hybrid
  engines (HyPer/Umbra Data Blocks, SingleStore) keep hot data in a row or
  uncompressed form and compress cold data. Our "replace, no second copy,
  1.1x on single-cell reads" demands both columnar footprint and row-store
  point latency.
- **Dense row ids.** Kuzu addresses a node's properties by a dense internal
  offset into node groups. Our node ids are sparse and gapped across id-window
  parts (`row != id`), so every read does part, group and binary search.
- **Mutable graph over an immutable base.** WAL, overlay deltas, snapshot
  timestamps, per-read `serves_at` gates and write-then-read paths stand the
  fast path down; engines that integrate column stores usually do so for
  immutable or append-mostly tables.
- **In memory.** Most column-store wins come from less I/O. Here everything is
  resident; the wins are footprint and scan bandwidth only, and encoded
  data has to be decoded or compared by kernels, against a compact path
  that needs neither.
- **A young storage library.** The store is built on a library that is
  itself moving (0.93 to 0.99) and built for scan pipelines with async
  IO, embedded in a synchronous engine, with random access still a proposal
  upstream.
- **Memory accounting.** Every growth is charged to the graph memory counter
  (ADR-0042) and caches are byte-bounded; engines that mmap or use a buffer
  manager meter differently.

## 9. Conclusion so far

1. The column-store thesis holds for scans, filters, aggregates, group-bys,
   pruning and footprint, and the branch demonstrates it with a verified
   differential suite.
2. The single-cell and small-batch classes cannot reach 1.1x of the compact
   record by tuning; the remaining cost is structural (RC1). Counters show
   decodes equal touched groups and cells equal ids on both sides.
3. The proposed per-class bars from the read-path evidence node (none
   applied, owner decision): clustered single 1.10, scattered single 1.30,
   IN-list batch 1.70, contiguous batch 1.40, whole-node with int keys 1.35;
   whole-node with string keys and `batch_read_1000` open.
4. RSS: the logical resident is below the compact path (measured), but the CI
   peak RSS is not. The overage is consistent with allocator and capacity
   slack of the decoded caches and peak timing; that is **unproven**. No claim
   of "not store resident" is supported until the post-collapse wait4 run.
5. Open nodes: `rp-string-fold-test-lock` (string dictionary folds),
   `rp-single-cell-and-span`, `rp-batch-remaining`, `rp-statement-context`,
   then the r5 CI measurement and the ADR/docs node.
6. Not fixed: ADR-1065 is `proposed` (route undecided, see below);
   `RETURN DISTINCT` on a single string key still builds one `Arc<str>` per
   row.

## 10. Questions for the reviewer

1. Is "replace, per-probe 1.1x, store at most as big as the record path" a
   coherent target, or should it be split into (a) scan and aggregate
   classes at a hard bar and (b) point and small-batch classes at a stated
   per-class bar?
2. Should point and whole-node reads keep a small resident hot-record
   structure (a hybrid, as other engines do), or is a decoded-group cache
   with a lighter gate chain enough?
3. Is it better to push columns further into the executor (vectorized scan
   operators that never build `Value` for folded columns) than to keep adding
   pushdowns behind the cell seam?
4. Is the pinned-library risk acceptable (0.95 on the branch, 0.99 behind a
   compat seam, a bump PR #2911 open)?
5. ADR-1065 route: land the proposed ADR alone first, or flip to accepted in
   the implementation PR (the PR title must not cite it while proposed).
6. Should the experiment stop at the current state and ship scan and
   aggregate pushdown only?

## 11. Source pointers

| Topic | Path |
|---|---|
| Governing ADR | `docs/adr/1065-vortex-row-group-property-base-tier.md` (also 0665, 0703, 0726, 0720, 1010, 1026) |
| Store | `relate/relate-executor/src/graph/vortex_store.rs`, `vortex_store/` |
| Row groups, cold reads | `vortex_store/row_group.rs`, `row_group/cold_read.rs`, `row_group/zones.rs`; compact side `graph/prop_store/{batch,records}.rs` |
| Column caches, zones, budget | `vortex_store/column_source.rs`, `column_source/{caches,group,column,chunk,leaf,row_batch}.rs` |
| Read context | `vortex_store/ctx.rs` |
| Filter and folds | `vortex_store/filter.rs`, `vortex_store/fold.rs`, `fold/column_key.rs` |
| 0.99 seam | `vortex_store/compat.rs`, `relate/relate-executor/build.rs` |
| Seam trait | `relate/relate-executor/src/graph/prop_store.rs:178` |
| Loader | `relate/relate-engine-api/src/export.rs:108,123`, `relate-executor/src/query_engine.rs:239`, `graph/restore.rs:205` |
| Differential tests | `relate/relate/tests/vortex_store_parity.rs`, `vortex_store_parity/`, `relate/relate/tests/whole_node_refresh_batch.rs` |
| CI lane | `scripts/vortex-ab.sh`, `scripts/vortex-ab-wait4.py`, `.github/workflows/vortex-ab.yml` |
| Round-1 research | `docs/design/vortex/` (`vortex-research-results.md`, `seam-findings.md`, `exec-surface-findings.md`, `workload-mapping-findings.md`) |
| Lab | `testing/relate-vortex-lab` |
