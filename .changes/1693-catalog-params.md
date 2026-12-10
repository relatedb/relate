### Fixed

- A parameter referenced only inside a catalog/admin clause (`SHOW
  DATABASES YIELD name WHERE name = $p`, `TERMINATE TRANSACTIONS $t`,
  `OPTIONS $p`) now rides the parameter predicate: the admission gate
  refuses it before dispatch, and EXPLAIN carries the 01N60
  ParameterMissing notice, matching the reference server (REL8-1843).
  The run-time refusal is unchanged.
