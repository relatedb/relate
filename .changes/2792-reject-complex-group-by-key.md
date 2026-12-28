### Fixed

- Under an explicit `GROUP BY`, repeating a complex grouping key (a
  pattern comprehension among them) inside an aggregating `RETURN`/`WITH`
  item now raises `AmbiguousAggregationExpression` instead of answering
  with first-row-of-group values: only a variable, a property access, or
  a static map access on a variable is a recognizable grouping key inside
  an aggregating expression, matching Neo4j.
