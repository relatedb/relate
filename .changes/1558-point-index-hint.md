### Fixed

- `USING POINT INDEX` query planner hints now parse, validate, and execute
  instead of failing with a syntax error — e.g.
  `MATCH (n:PtC) USING POINT INDEX n:PtC(v) WHERE n.v = point({x: 1.0, y: 2.0}) RETURN n.id`.
  Compatible equality, `point.withinBBox`, and bounded `point.distance`
  predicates fulfil the hint, while `IS NOT NULL`-only predicates remain
  rejected (`42N76`).
