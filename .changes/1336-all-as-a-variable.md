### Fixed

- `ALL` after `RETURN` or `WITH` is a variable when no return item can
  follow it, as in Neo4j: `WITH 1 AS all RETURN all`,
  `SHOW CONSTRAINTS YIELD name AS all … RETURN all, unique` and
  `RETURN all, 2 AS b` parse and run instead of failing with a syntax
  error. `RETURN ALL 1`, `all(x IN … WHERE …)` and `count(ALL x)` are
  unchanged (ADR-0792).
