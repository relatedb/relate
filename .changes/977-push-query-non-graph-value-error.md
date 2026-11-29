### Changed

- `relate push --query` now fails with a shape error when a returned variable
  holds a scalar at run time, such as `UNWIND [1, 2] AS n RETURN n` or
  `WITH 1 AS n RETURN n` (both pass the static graph-shape check). The scalar
  was previously dropped silently; a `null` cell (an absent `OPTIONAL MATCH`
  element) is still skipped.
