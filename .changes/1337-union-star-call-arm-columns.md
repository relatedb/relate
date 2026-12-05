### Fixed

- A UNION arm of the form `CALL (*) { … } RETURN *` inside a `WHEN` branch
  or an `EXISTS`/`COUNT`/`COLLECT` body no longer fails with `UNION
  requires same columns`; the star expands only the names the arm itself
  introduces.
