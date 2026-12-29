# Vortex A/B: the paired store-off versus store-on harness

`scripts/vortex-ab.sh` is the paired measurement behind the experimental
Vortex property store ([ADR-0703](../adr/0703-vortex-store-preview-gate.md),
the preview gate). It answers one question per probe: with the store on, does
the read cost more than the same read with the store off — and, in its
store-off parity mode, does this branch's store-off path cost more than the
same binary built from `origin/main`?

The protocol is paired and alternating:

1. **Build once.** One release `relate` CLI with the `vortex-store` and
   `parquet` features.
2. **One checkpoint.** A parquet-wide checkpoint of `:Item` nodes carrying one
   promoted `key`, a second `grp` property and a string-heavy promoted `tag`
   (about 60 bytes per row), each node with a self-loop `:NEXT` relationship
   (2,000,000 nodes with an Int key by default). The node and relationship row
   counts, and the `tag` column's presence on every row, are validated
   against the request before any run; the checkpoint is cached under
   `$TMPDIR` and regenerated only when the node count or key kind changes.
3. **Seven runs per arm, alternating.** Run 1 opens the store-off copy, then
   the store-on copy; run 2 does the same, through run 7. Every run gets its
   **own fresh copy** of the checkpoint, so no run sees a sibling's lock
   files or warm state. The store-on arm adds `--vortex-store`; the store-off
   arm passes no store flag and runs with `RELATE_PREVIEW` unset, so an
   exported preview value cannot leak into the baseline.
4. **The 1-minute load average is recorded before every run** (on stderr,
   `vortex-ab: off run 1: 1-min load 3.42`). Any run above **load 13** is
   flagged with a `LOAD WARNING` line and counted in the closing summary; the
   run still completes, because a busy host is reported, not repaired.
5. **Median per probe.** Each probe's samples per arm are the per-statement
   `execute_ms` from the CLI's `--timings` output across the seven runs (the
   single-read probes carry one sample per id). Each arm's nearest-rank median
   is the figure the report's plain ratio is taken between.
6. **Peak RSS per probe.** Every probe process is one fresh child of
   `scripts/vortex-ab-wait4.py`, which reads the child's own `os.wait4`
   rusage: maximum resident set (KiB — `ru_maxrss` is bytes on macOS and
   KiB on Linux, normalized), user and system CPU seconds, and wall seconds.
   No `time(1)` flag decides whether the measurement happens: the hosted
   Linux runner's `time(1)` has no `-v` output, and BSD's `-l` is not on
   every host. Each arm's median maximum resident set is one row per probe,
   and a `PASS`/`FAIL` line says whether the second arm stayed at or below
   the first on every probe. The checkpoint carries the numeric `key`/`grp`
   columns and the string-heavy `tag` column (about 60 bytes per row), so
   the comparison covers numeric and string memory in one dataset.
7. **`agg_count_where` CPU over wall.** After the RSS table, one fresh
   process per arm runs 100 copies of the `agg_count_where` statement on a
   fresh copy, measured by the same wrapper: CPU seconds (user+sys) divided
   by the process's wall seconds, with the store-on `PASS`/`FAIL` against
   **1.5** — the pushed fold is expected to keep more than one core busy.
8. **Store-side read counters.** After the resource tables, one store-on run
   per probe reads the CLI's `vortex-counters {json}` stderr line
   (`RELATE_VORTEX_COUNTERS=1`): leaf-cache hits/misses/evictions, chunk
   decodes, and single cells served by the cursor versus a typed decode.

## Probes

Every probe belongs to a **read class** (the report prints the class and that
class's bar beside the row). The read-only aggregate probes return a count or
an aggregate over properties (`count(n.key)`, `sum(size(keys(n)))`,
`sum(size(keys(properties(n))))`) so the Rust read operation is measured, not result
rendering; the `properties(n)`/whole-node probes stay as the end-to-end rows.

| Probe | Class | Statement |
| --- | --- | --- |
| `point_scattered` | `scattered_single` | `MATCH (n) WHERE id(n) = <id> RETURN n.key`, 200 ids spread over the whole range, one statement each |
| `point_clustered` | `clustered_single` | the same shape, 200 ascending ids inside one row group (group 10) |
| `point_sequential` | `clustered_single` | the same shape, 200 ascending ids from 0 |
| `point_warm` | `clustered_single` | the same 10 ids repeated 20 times in one process (the decoded group warms) |
| `whole_node` | `scan_proj` | `MATCH (n) WHERE id(n) = <id> RETURN properties(n)`, the scattered 200 ids |
| `count_key` | `aggregate` | `MATCH (n) RETURN count(n.key)` |
| `sum_keys` | `aggregate` | `MATCH (n) RETURN sum(size(keys(n)))` (whole-node read, no map) |
| `sum_props` | `aggregate` | `MATCH (n) RETURN sum(size(keys(properties(n))))` (whole-node read, no result map; `size()` rejects a map, so the key list is sized) |
| `batch_in_1` / `_10` / `_100` / `_1000` | `batch_read` | `MATCH (n) WHERE id(n) IN [<scattered ids>] RETURN count(n.key)`, one statement |
| `batch_range` | `batch_read` | `MATCH (n) WHERE id(n) >= 100000 AND id(n) < 101000 RETURN count(n.key)` |
| `batch_read_1000` | `batch_read` | `UNWIND range(0, 999) AS i WITH collect(i) AS ids MATCH (n:Item) WHERE id(n) IN ids RETURN properties(n)` |
| `batch_key_1000` | `batch_read` | the same 1000-id batch read projected to `n.key` |
| `order_asc` / `order_desc` | `sort_key` | `RETURN n.key ORDER BY n.key [DESC] LIMIT 10` |
| `distinct` | `sort_key` | `RETURN DISTINCT n.key ORDER BY n.key` |
| `whole_scan` | `scan_proj` | `MATCH (n) RETURN n LIMIT 10000` |
| `scan_proj` | `scan_proj` | `MATCH (n) RETURN n.key LIMIT 100000` |
| `expand_prop` | `scan_proj` | `MATCH (n:Item)-[:NEXT]->(m) RETURN m.key LIMIT 10000` |
| `filter_*` | `scan_filter` | the filtered counts below |
| `agg_*` / `group_agg*` | `aggregate` | the folds below |

The filtered counts: `filter_scan` (`WHERE n.key < <half> RETURN count(n)`),
`filter_and` (`WHERE n.key >= <half> AND n.grp = 1`), `filter_or`
(`WHERE n.key = <a> OR n.key = <b>`), `filter_not`
(`WHERE NOT n.key = <a>`), `filter_is_null` / `filter_is_not_null`
(`WHERE n.key IS [NOT] NULL`).

The folds: `agg_count_prop`, `agg_min_prop`, `agg_max_prop`, `agg_avg_prop`
(`RETURN n.key AS k, <func>(n.key) AS v ORDER BY k`); `agg_count_where`,
`agg_min_where`, `agg_max_where` (`WHERE n.key > <bar> RETURN <func>(n.key)
AS v`); `group_agg` (`RETURN n.key AS k, count(n) AS c, sum(id(n)) AS s ORDER
BY k`, the expression-operand grouping aggregate); `group_agg_labels`,
`group_agg_id`, `group_agg_expr`.

A **string** key carries no `agg_avg_prop`: the aggregate raises over
strings, so that probe is skipped for the kind rather than aborting the run.
`ORDER BY`/`LIMIT` keep every capped result a deterministic row set.

The `agg_count_where` statement is also repeated 100 times into one fixture
file for the CPU-over-wall measurement; that loop file is not a probe and
never enters the ratio or RSS tables.

## Judging a run

The judgment is the **plain ratio** of the two medians, against a **per-class
bar**:

- **Store-on versus store-off**: `ratio = on_median ÷ off_median`. Every class
  is expected within **1.10×** the store-off read except a **scattered cold
  single-id**, judged at **1.30×** and reported with its absolute
  per-statement delta in microseconds. A row above its class's bar prints
  `slow`; at or below it prints `pass`.
- **Store-off versus main**: `ratio = branch_median ÷ main_median`, expected
  within **1.05×** the binary built from the ref on every class. A row above
  1.05 prints `slow`; at or below it prints `pass`.

Every row also prints both arms' absolute `min` and `p50` `execute_ms`, so a
ratio is read beside the absolute cost it scales. The store-on run prints its
store-side read counters per probe (leaf-cache hits/misses/evictions, chunk
decodes, cursor-served vs typed-decoded single cells) after the ratio table.

The resource rows are read the same way: a probe's peak RSS `PASS` means the
second arm stayed at or below the first on the same checkpoint (`FAIL`
otherwise, and the verdict line names every probe over), and the
`agg_count_where` store-on `cpu/wall` `PASS` means user+sys over wall reached
1.5.

All of these are reporting rules, not gates (the sqlite-gate rule): a `slow`
row or a `FAIL` RSS row never changes the exit status. The script exits
non-zero only on something it cannot read back — a failed open, a probe pass
whose `--timings` line count does not match its statements (a silently short
distribution would make the median a lie), or a wait4 stats file the wrapper
could not write.

### The node counts: 200,000 in the CI lane, 500,000 for the measurement

The quiet-box measurement (`paired-ab-measure`) runs the harness at
**500,000 nodes** — about 61 of the store's 8192-row groups — so a
group-level regression cannot hide in a handful of groups at the probe sizes.
The CI lane (`.github/workflows/vortex-ab.yml`) runs the same harness at
**200,000 nodes**: still about 24 groups, past every group boundary the bars
judge, while two cold release builds plus two sweeps plus the Pokec probes fit
the job's 150-minute timeout. At 500,000 each sweep's checkpoint generation
and per-run scan cost grow without changing which ratios the lane reports, so
the lane's number is the one the recipe prints and the 500,000-node quiet-box
run is the absolute figure.

## Running it

The paired store-off / store-on comparison:

```
scripts/vortex-ab.sh --paired
```

A quick size while iterating (finishes in a couple of minutes on a 20,000-node
checkpoint):

```
scripts/vortex-ab.sh --paired --nodes 20000
```

The store-off parity A/B against `origin/main`:

```
scripts/vortex-ab.sh --paired --against-main
```

or against a named ref:

```
scripts/vortex-ab.sh --paired --against-main origin/main
```

Run from the repository root. The first invocation compiles the CLI in release
mode, which takes minutes; later invocations reuse cargo's cache. The
checkpoint cache is keyed by node count and key kind, so changing either
regenerates once and then reuses. `--against-main` additionally exports the
ref's tree with `git archive` and builds it into its own target dir, so the two
arms never share cargo artifacts; a fresh export is a full release build.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--paired` | on | the store-off versus store-on comparison; the explicit spelling of the default mode |
| `--nodes N` | `2000000` | node count of the generated checkpoint; at least 200 (the single-read probe's id count) |
| `--key-kind int\|float\|string` | `int` | the promoted key's value kind; the property is always `key` (a string key skips `agg_avg_prop`) |
| `--against-main [REF]` | off | run the store-off parity A/B instead: this branch's store-off CLI against the CLI built from `REF` (default `origin/main`) |
| `-h`, `--help` | | print usage and the environment variables |

## Environment

| Variable | Effect |
| --- | --- |
| `TMPDIR` | root of the checkpoint cache: `$TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>`; per-run copies live under `$TMPDIR/vortex-ab-runs.*/` and are removed on exit; the `--against-main` tree export and target dir live under `$TMPDIR/relate-vortex-ab/` |
| `CARGO_TARGET_DIR` | cargo's build output; the CLI is read from `<CARGO_TARGET_DIR>/release/relate` (default `<repo>/target`) |
| `VORTEX_AB_MAIN_TARGET` | the `--against-main` ref build's cargo target dir (default `$TMPDIR/relate-vortex-ab/target-<ref>`) |
| `VORTEX_AB_PROC_LOADAVG` | the load-average file the `sysctl` probe falls back to (default `/proc/loadavg`) |

## Output

The report opens with what it measured: the checkpoint's node count and key
kind, and — under `--against-main` — the ref commit the main-ref arm was
built from. Then one row per probe on stdout: the probe's class, that class's
bar, both arms' absolute `min` and `p50` `execute_ms`, the absolute
per-statement delta, and the min and p50 ratios with verdicts. Column headers
name the arms (`off_min`, `off_p50`, `on_min`, `on_p50` for the off/on mode;
`main_*` and `off_*` for the parity mode).

```
vortex-ab: dataset: nodes=200000, numeric key (--key-kind int) beside a string-heavy tag
vortex-ab: against-main arm: origin/main @ 6fcf7d6ed0e2…
probe              class             bar    off_min    off_p50    on_min    on_p50  delta_us     min       p50 verdict
point_scattered    scattered_single 1.30     0.0410     0.0430    0.0500    0.0520    +9.0     1.220 pass  1.209 pass
point_clustered    clustered_single 1.10     0.0300     0.0320    0.0330    0.0340    +2.0     1.100 pass  1.063 pass
...
batch_read_1000    batch_read       1.10    12.4000    12.7000   11.9000   12.1000  -0.6      0.960 pass  0.953 pass
order_asc          sort_key         1.10     8.1000     8.3000    7.9000    8.0000  -0.3      0.975 pass  0.964 pass
...
```

Absolute `execute_ms` is the raw per-statement cost; the ratio is that cost
scaled. The ratio is read against the class's bar: `store-on ÷ store-off`
against 1.10 (1.30 for `scattered_single`), and `off ÷ main` against 1.05 under
`--against-main`. After the ratio table, stdout carries the peak-RSS rows
(median of the runs, KiB) and their verdict, then the CPU-over-wall rows and
verdict, then the store-on read counters:

```
vortex-ab: peak RSS of the engine process per probe (median of 7 runs, KiB; nodes=200000, numeric key + string-heavy tag)
probe                 off_rss_kb    on_rss_kb   ratio verdict
point_scattered            93184        88640   0.951 PASS
whole_node                 99072        91216   0.921 PASS
...
vortex-ab: RSS verdict: store-on <= store-off on 38/38 probes: PASS
vortex-ab: agg_count_where CPU over wall (user+sys / wall, 100 statements per process)
arm           cpu_s   wall_s  cpu/wall
store-off     0.610    0.640     0.953
store-on      0.870    0.410     2.122
vortex-ab: agg_count_where store-on cpu/wall: 2.122 (bar 1.5: PASS)
```

The counters table (one store-on run per probe):

```
probe                   hits   misses   evicts  decodes   cursor  decoded
point_scattered           84      116        9      116      113       87
batch_in_1000             16        3        0        3     1016        0
```

The stderr stream carries the per-run 1-minute load stamps and a closing
`load warnings: N run(s) above 13` (or `none`).

A ratio is only meaningful on the same host in one invocation; absolute
numbers are host-class properties.

## Reading it

- **Median of seven per arm**, over the same host in one invocation: the
  store-off arm is the reference in the off/on mode and the main-ref arm is
  the reference in the parity mode. The load stamps say whether the host was
  quiet; absolute numbers are host-class properties, so compare runs on the
  same host, not across machines.
- **The single-read probes are one id per statement**, all in one process per
  probe and run, so their samples are per-statement execute times without an
  open cost. Every other probe is one statement per run; its median is over
  the five runs.
- **Fresh copy, alternating arms**: the two arms never share a database copy,
  and no arm runs twice in a row, so an ordering effect lands on both arms
  alike. A run above load 13 is flagged for exactly the same reason — a busy
  host can move a median, and the stamp is what lets a reader discount it.
