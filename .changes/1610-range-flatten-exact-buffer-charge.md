### Fixed

- `range()` and `coll.flatten()` are charged the exact buffer they allocate
  instead of its next power of two, so a list that fits the per-value
  expression cap (`--expression-memory-limit`, default 256 MiB) is no longer
  refused: `range(1, 4194305)` was reported as a 384 MB value against the
  cap although its buffer is 192 MiB. Under the default cap the limit is now
  5,592,404 elements (a list slot is 48 bytes); the CLI spec states it.
