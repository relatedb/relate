### Fixed

- `CALL … IN TRANSACTIONS … ON ERROR BREAK` no longer re-derives the
  body's export columns, rebuilds the status map, and re-measures the
  workspace charge for every residual row after the break: the drain
  caches the per-statement shape and emits the never-started rows in
  bounded batches — 0.20 s instead of 0.56 s for 1M residual rows
  (REL8-2706). The residual rows are still all emitted, as Neo4j's
  semantics require.
