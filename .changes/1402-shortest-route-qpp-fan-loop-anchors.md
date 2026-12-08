### Changed

- `SHORTEST`, `ALL SHORTEST`, `ANY SHORTEST` and the counted selectors over a
  1-hop quantified path pattern now run on the shortest-path route when an end
  is unbound, both ends are unbound, or one variable is repeated at both ends,
  where they previously fell back to the exhaustive walker. Answers are
  unchanged; rows without an `ORDER BY` may come back in a different order, as
  they always could.
