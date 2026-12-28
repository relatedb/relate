### Fixed

- A `RETURN`'s `ORDER BY` key reading a variable the projection does not
  output now fails the statement when its evaluation fails (e.g.
  `1/0 + n.area`, a `CASE` arm that divides by zero, an invalid `point()`
  argument) instead of silently sorting the rows under a null key — the
  same error the projected-alias, `WITH … ORDER BY` and constant-key forms
  already raise, matching Neo4j. Keys over names the row still binds keep
  ordering by them, and aggregating projections keep their pinned
  null-key answers.
