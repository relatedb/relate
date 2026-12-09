### Fixed

- Strict comparison of two equal UUIDs (`u < u`, `u > u`) now returns `null`
  instead of `false`, matching Neo4j: UUIDs are unordered. `<=`, `>=`, `=`
  and `<>` are unchanged.
