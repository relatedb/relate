### Fixed

- MCP `write_cypher` now returns the rows of a statement ending in `RETURN`
  (`CREATE (n:X {k: 1}) RETURN n.k AS k` answers `rows: [{"k": 1}]`) beside
  the mutation counters under `stats`, instead of reporting the returned
  column with no rows (ADR-0819).
