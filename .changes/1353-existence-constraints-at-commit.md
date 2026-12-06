### Fixed

- An explicit transaction checks property-existence constraints
  (`REQUIRE x.prop IS NOT NULL`) when it commits, as Neo4j does, instead of
  at each statement: a write that leaves the property missing succeeds
  inside the open transaction, later statements see it and can repair it,
  and the commit fails — rolling the transaction back — only if a violation
  remains. Auto-commit statements, uniqueness, key, type and label
  constraints still check at the statement (ADR-0797).
