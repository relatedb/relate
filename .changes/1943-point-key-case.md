### Fixed

- `point()` map keys now follow Neo4j's case rule in the planner and the
  executor alike: `x`, `y`, `latitude` and `longitude` match exactly, so
  `point({X: 1, Y: 2})` is an `InvalidPoint` error at plan time, while `z`,
  `height`, `crs` and `srid` ignore case (`CRS: 'wgs-84'` and `Srid: 4326`
  were silently ignored before). A null `crs` or `srid` now gives a null
  point, and two spellings of one key are an error.
