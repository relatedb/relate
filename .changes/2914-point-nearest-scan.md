### Changed

- Exact nearest (`ORDER BY point.distance(n.p, origin) LIMIT k`) streams
  from the POINT index through one composable physical operator: every
  predicate `NodeBytecode` compiles — inline or clause `WHERE`, `OR`, `NOT`,
  a parameter, a second equality — now reads only the page it needs.
  Answers are unchanged.

### Removed

- The `RELATE_POINT_FILTERED_NEAREST` diagnostic variable, with the
  filtered-nearest executor arm it switched. The operator never changes an
  answer, so there is nothing to switch off: the interpreter answers every
  view or page the walk cannot serve.
