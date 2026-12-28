### Fixed

- `toString()` of a map writes a Unicode identifier key bare, matching
  Neo4j: `toString({`日本語`: 2})` now renders `{日本語: 2}` instead of
  backticking the key. Keys that need quoting — a space, a hyphen, a
  digit start, a dot — are backticked as before.
