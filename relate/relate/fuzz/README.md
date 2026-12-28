# Open-path fuzzing (hostile store files)

Seven targets feed one mutated file at a time through the public API,
read-only, seeded from the golden stores in `testdata/stores`:

| Target | Input is | Opened as |
| --- | --- | --- |
| `bundle` | a whole `.rl` file | `Database::open_bundle_bytes` |
| `wal_segment` | `wal/00000002.log` of the `tail-full` golden dir | `open_read_only` |
| `manifest` | `manifest.json` of the `parquet` golden dir | `open_read_only` |
| `parquet_shard` | a node shard of `tail-full` | `open_read_only` |
| `graph_json` | `graph.json` of the `json` golden dir | `open_read_only` |
| `relate_yaml` | `relate.yaml` added to the `parquet` dir | `open_read_only` |
| `vault_md` | `Tail/one.md` of the `markdown` vault | `open_read_only` |
| `seeded_defect` | test-only: `PAN...` panics, `OOM...` holds one allocation just above the bound | proves the lane sees both: the nightly runs one leg per defect, each with only its own seed |

A finding is a panic, a hang (`-timeout=30`), or live heap above
**64 x the input length + 32 MiB** (`BOUND_FACTOR`, `BOUND_FLOOR` in
`src/lib.rs`): the counting allocator aborts with `memory bound exceeded`
before the process can be OOM-killed. A writable open mutates an untrusted
directory (repairs a torn WAL tail, sweeps orphans), so only read-only opens
are fuzzed.

## Tuning the bound

`RELATE_FUZZ_REPORT=1 <target> -runs=0 seeds/<target>` prints each valid seed's
peak live heap. On the golden seeds the largest peak is about 375 KB (a
45 KB bundle peaks at 351 KB, 7.8x its length); 64x leaves 8x headroom over
the worst valid seed at the seeds' size, and the 32 MiB floor covers the
engine's fixed structures for tiny inputs (an 8-byte input opens at 369 KB).
The seeds are small: a larger real store may have a different ratio, so a
red result from a valid-store-shaped input is read as a finding about the
open path, not as a reason to widen the bound.

## Run locally

```sh
cd relate/relate/fuzz
cargo install cargo-fuzz --version 0.13.2 --locked
cargo +nightly-2026-12-01 fuzz build --features seeded-defect
./seeds.sh                       # writes ./seeds/<target>
RELATE_FUZZ_REPORT=1 target/<triple>/release/bundle -runs=0 seeds/bundle
target/<triple>/release/bundle corpus/bundle seeds/bundle -max_total_time=60 -timeout=30
```

Environment: `RELATE_FUZZ_GOLDEN` (the golden store set; default
`testdata/stores/v1.7.0`), `RELATE_FUZZ_REPORT` (print the peak per input).
Nightly lane: `.github/workflows/plan-work-fuzz-nightly.yml` (`open-fuzz-build`,
`open-fuzz`).
