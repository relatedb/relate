### Fixed

- `CALL () { USE neo4j … }` now runs like `CALL { USE neo4j … }`: a bare or
  dotted `USE` graph name inside a scope-clause subquery is a graph name, not
  a variable, instead of failing with `UndefinedVariable`.
