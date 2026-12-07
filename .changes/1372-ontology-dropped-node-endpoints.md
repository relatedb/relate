### Fixed

- `db.ontology.apply()` now applies ontologies whose relationships reference
  property-less nodes (or nodes whose properties are all unrepresentable,
  with no implied labels) instead of failing with `SyntaxError: implies
  in-situ reference must name a declared node type`. The dropped nodes remain
  reported in `skipped`, and relationships targeting them emit plain
  label-only endpoints that still enforce source and target label
  constraints.
