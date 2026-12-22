### Fixed

- `MATCH (m) RETURN *, toFloat(m.p1) + count(*) AS x` and the like now run:
  a property of a variable that `*` carries is the group's own value, so it
  may be read beside an aggregate through a scalar call or an operator, as
  Neo4j allows. It was rejected as an ambiguous aggregation expression.
