### Fixed

- `relate push` of nodes carrying `datetime()`/UTC-zone datetimes, VECTOR
  properties (every coordinate kind — previously all failed except
  `FLOAT32`), or ±∞ FLOAT properties now succeeds against Neo4j/Aura
  instead of failing with HTTP 400: the encoder emits the server's own
  spellings (`OffsetDateTime …Z` for UTC-zone datetimes, the
  `INT8`/`INT64`/`FLOAT64` `coordinatesType` vocabulary,
  `Infinity`/`-Infinity`). A VECTOR property with `FLOAT16`/`BFLOAT16`
  coordinates or a non-finite coordinate now fails before any request
  with a named reason instead of a remote 400.
