### Fixed

- `x IN $list` queries past 65,536 elements or 1 MiB of strings no longer fall
  back to a linear scan: the membership index is now scoped to each statement
  and parallel worker with speculative workspace accounting, and `RangeSeek::In`
  candidate re-checks reuse the same indexed membership lookup.
