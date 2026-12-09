### Fixed

- Aggregate arguments now reject `rand()` and `randomUUID()` wherever they
  hide (under `CASE`, list and map literals, comprehensions, subscripts,
  map projections, nested subqueries) with the compile-time
  `NonConstantExpression` Neo4j raises, instead of answering a count.
