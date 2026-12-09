### Fixed

- `ORDER BY` after `DISTINCT`, implicit aggregation, or `GROUP BY` now
  matches projected function expressions case-insensitively on the
  function name (for example `RETURN DISTINCT abs(n.age) ORDER BY
  ABS(n.age)`) instead of failing with `UndefinedVariable`, while
  preserving projected column display names and keeping variables,
  property keys, and other identifiers case-sensitive.
