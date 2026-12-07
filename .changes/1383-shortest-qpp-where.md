### Fixed

- `SHORTEST` and `ANY` selectors over 1-hop parenthesized quantified path
  patterns carrying group-level `WHERE` predicates or unanchored fan/loop
  endpoints now route through `shortest_route` BFS instead of falling back
  to exhaustive GPM enumeration and hanging on cyclic graphs.

### Added

- `PROFILE` now reports `KernelRung: "shortest-route"` (`[kernel shortest-route]`)
  for `MATCH` clauses served by the shortest-path engine instead of `"walker"`.
