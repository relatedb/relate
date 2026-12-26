### Changed

- Serve `min`/`max` from `RANGE` index endpoints even behind redundant `IS NOT NULL` guards, and serve low-cardinality `count(DISTINCT)` directly from live `RANGE` index keys (ADR-1019).
