### Fixed

- A `USING INDEX` hint on a variable whose pattern label is a disjunction —
  `MATCH (n:Movie|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat'`
  — is no longer refused as unfulfillable: a pattern label disjunction now
  serves a hint on an arm's label, as Neo4j does, in the plain, RANGE and
  TEXT spellings. Hints whose label no arm carries, and a disjunctive label
  predicate in WHERE, are still refused.
