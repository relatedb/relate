### Fixed

- A map comprehension's local variables no longer fail as undefined in a
  post-projection `ORDER BY` or `WHERE`:
  `MATCH (n) RETURN count(*) AS c ORDER BY { x IN ['a'] | x: x }` now runs.
