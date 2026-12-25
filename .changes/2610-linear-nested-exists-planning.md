### Fixed

- Planning deeply nested `EXISTS` / `COUNT` / `COLLECT` subqueries now runs in
  linear time instead of re-walking nested bodies quadratically.
