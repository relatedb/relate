### Fixed

- `count { MATCH … }` subqueries without an explicit `RETURN` now fold rows into
  one integer in constant memory instead of materializing every matched row
  (eliminating multi-gigabyte RSS spikes on large or unbounded trail counts).
