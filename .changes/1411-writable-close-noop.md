### Fixed

- A Python writable `connect(...)` + `close()` with nothing committed no longer
  rewrites a single-file `.rl` store: `close()` takes the close-path checkpoint
  shape and writes no byte when nothing is pending over the published snapshot
  (ADR-0646). `flush()` and `reset()` still always checkpoint.
