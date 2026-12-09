### Fixed

- A composite index hint such as `USING INDEX n:Comp(a, b)` now needs an
  index-servable predicate on every hinted property, as Neo4j requires; a
  query constraining only `n.a` fails with the unfulfillable-hint error
  instead of running.
