### Fixed

- `SET v = map` and `SET v += map` over a variable bound to a scalar, list, map or path, and a `CREATE` or `MERGE` pattern node that reuses a name bound to a non-node, now fail at plan time (including under `EXPLAIN` and over zero rows) with a SyntaxError, instead of failing only when a row reaches the write.
