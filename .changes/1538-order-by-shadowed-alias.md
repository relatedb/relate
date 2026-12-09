### Fixed

- `ORDER BY` now accepts a key that verbatim repeats a projected item even when
  a scalar alias in the same `RETURN`/`WITH` clause reuses the item's variable
  name (`RETURN c1.title AS t, 1 AS c1 ORDER BY c1.title`), matching Neo4j
  (REL8-3145).
