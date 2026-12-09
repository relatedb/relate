# Vortex A/B: store-on versus store-off memory, open time and point reads

`scripts/vortex-ab.sh` is the repeatable measurement behind
[ADR-0734](../adr/0734-vortex-row-group-property-base-tier.md) point 8 and
the measurement point 9's preview gate is read from: one parquet-wide checkpoint,
opened three times with the Vortex property store off and three times with it
on, reporting each arm's median peak RSS, open time and query p50 as one JSON
line. It runs on Linux and macOS; [`vortex-ab.yml`](../../.github/workflows/vortex-ab.yml)
is the dispatch-only CI lane that runs it and renders the job summary.

The harness builds the release `relate` CLI with the `vortex-store` and
`parquet` features once per invocation, then generates a checkpoint of
`:Item` nodes carrying one promoted key (2,000,000 nodes with one Int key by
default), reusing a cached copy when one is present. Each of the six runs
gets a fresh copy of that checkpoint and does two things:

1. one `relate query 'RETURN 1' --read-only` process under `time(1)`, whose
   peak RSS and wall clock are the run's open cost (store-on adds
   `--vortex-store`, so the promoted `key` column is served by the column
   source and dropped from the compact records; store-off passes neither, so
   an exported preview flag cannot leak into the baseline);
2. one `--jsonl --timings` process per point probe, so neither reads a
   decode cache the other filled — the **whole-node** read
   (`RETURN properties(n)`, the compact row with the promoted column merged
   in) and the **promoted-key** point read (`RETURN n.key`), both
   `WHERE id(n) = <mid>` on the checkpoint's middle node — with the p50 of
   each taken over the three runs.

Peak RSS comes from `time(1)` — GNU `-v` on CI Linux, BSD `-l` on macOS — and
the load average from the host's own source (`sysctl -n vm.loadavg` or
`/proc/loadavg`). Both are probed on observed output at start-up: a host with
neither fails there by name, before the build, not at run 1 as a misreported
open failure.

## Running it

```
scripts/vortex-ab.sh
```

A quick size, useful while iterating:

```
scripts/vortex-ab.sh --nodes 200000
```

Run from the repository root. The first invocation compiles the vortex tree in
release mode, which takes minutes; later invocations reuse cargo's cache. The
checkpoint cache is keyed by node count and key kind, so changing either
regenerates once and then reuses.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--nodes N` | `2000000` | node count of the generated checkpoint |
| `--key-kind int\|float\|string` | `int` | the promoted key's value kind; the property is always `key` |
| `-h`, `--help` | | print usage |

## Environment

| Variable | Effect |
| --- | --- |
| `TMPDIR` | root of the checkpoint cache: `$TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>`; per-run copies live under `$TMPDIR/vortex-ab-runs.*/` and are removed on exit |
| `CARGO_TARGET_DIR` | cargo's build output; the CLI is read from `<CARGO_TARGET_DIR>/release/relate` (default `<repo>/target`) |
| `VORTEX_AB_TIME` | the `time(1)` binary each open is wrapped in (default `/usr/bin/time`; a GNU or BSD build) |
| `VORTEX_AB_PROC_LOADAVG` | the load-average file the sysctl probe falls back to (default `/proc/loadavg`) |

## Output

One JSON line on stdout and nothing else:

```json
{"rss_off_mb":429.4,"rss_on_mb":321.5,"rss_delta_pct":-25.13,"open_off_s":0.970,"open_on_s":0.870,"open_delta_pct":-10.31,"rss_band_mb":493.8,"rss_verdict":"pass","whole_node_p50_off_ms":0.012,"whole_node_p50_on_ms":0.639,"whole_node_band_ms":0.512,"whole_node_verdict":"breach","point_read_p50_off_ms":0.011,"point_read_p50_on_ms":0.122,"point_read_band_ms":0.511,"point_read_verdict":"pass","loads":[{"mode":"off","run":1,"loadavg":[20.02,19.47,19.68]},{"mode":"on","run":1,"loadavg":[20.02,19.47,19.68]},{"mode":"off","run":2,"loadavg":[18.98,19.26,19.61]},{"mode":"on","run":2,"loadavg":[18.98,19.26,19.61]},{"mode":"off","run":3,"loadavg":[18.98,19.26,19.61]},{"mode":"on","run":3,"loadavg":[18.98,19.26,19.61]}]}
```

| Key | Meaning |
| --- | --- |
| `rss_off_mb` | median peak RSS of the three store-off opens, MB (1024 × 1024 bytes) |
| `rss_on_mb` | median peak RSS of the three store-on opens, MB |
| `rss_delta_pct` | store-on relative to store-off, percent |
| `open_off_s` | median wall seconds of one store-off open process |
| `open_on_s` | median wall seconds of one store-on open process |
| `open_delta_pct` | store-on relative to store-off, percent |
| `rss_band_mb` | ADR-0245's memory band for the pair: 1.15 × `rss_off_mb` |
| `rss_verdict` | `pass` or `breach` for `rss_on_mb` against that band |
| `whole_node_p50_off_ms` | median execute time of the whole-node point read, store off, ms |
| `whole_node_p50_on_ms` | the same with the store on |
| `whole_node_band_ms` | ADR-0245's latency band for the pair: max(1.5 × off, off + 0.5 ms) |
| `whole_node_verdict` | `pass` or `breach` for the store-on p50 against that band |
| `point_read_p50_off_ms` … `point_read_verdict` | the promoted-key point read's four fields, same shape |
| `loads` | the load average (1/5/15 min) stamped before each of the six runs, in run order: off 1, on 1, off 2, … |

## Reading it

- **Median of three**, a middle row rather than a best-of. The load stamps say
  whether the host was quiet; absolute numbers are host-class properties, so
  compare runs on the same host, not across machines.
- **The band is ADR-0245's, applied off-to-on.** Both arms run on one host in
  one invocation, so the store-off arm is the reference: latency passes within
  `max(1.5 × off, off + 0.5 ms)`, memory within `1.15 × off`. The 3.0 latency
  factor `scripts/compare-query-latency.py` carries widens a per-PR compare
  against a freeze made on another (quieter) host, which this A/B never does.
- **Reporting, never gating** (the sqlite-gate rule): no threshold — a band
  breach included — fails the script or the CI lane. It fails only on a run it
  cannot read back: a failed open, a `time(1)` output missing its peak-RSS or
  real line, a timing pass without its two `--timings` lines.
- **Both OSes**: GNU `time -v` reports peak RSS in kbytes and elapsed as
  `h:mm:ss`; BSD `time -l` reports bytes and a value-first `real` line. The
  script normalizes both to bytes and seconds, and picks the load source from
  what the host prints.
- **Open time is the whole process** — `relate query 'RETURN 1' --read-only`
  including process startup. Both arms pay that startup alike, so the delta is
  the store's.
