### Fixed

- `RELATE_CHECKPOINT_INTERVAL_SECS` with a value that is not a
  non-negative whole number now fails the open naming the variable and the
  value, instead of silently using the 300 s default.
- A blank `RELATE_LOAD_CSV_DIR` or `RELATE_SHARD_TARGET_BYTES` now means
  unset (local `LOAD CSV` stays denied; the 256 MiB shard default applies),
  like every other value variable, instead of failing the open or the
  checkpoint.
