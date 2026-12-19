### Fixed

- `EXISTS { ... }` and `COUNT { ... }` bare-pattern shorthands now accept path
  selectors, path modes, and named path variables without a leading `MATCH`
  (e.g. `EXISTS { SHORTEST 1 (a)-->+(b) }`, `COUNT { pt = (a)-[]->(b) }`).
- `MATCH ALL shortestPath(...)` and `MATCH ALL allShortestPaths(...)` are now
  accepted, and non-selective `ALL` selectors no longer trigger
  `InvalidShortestPathMixing` alongside `shortestPath()` in a subquery body.
- Unquantified parenthesized path patterns juxtaposed with a quantified path
  pattern (e.g. `MATCH ((a)-->(b)) ((x)-->(y))*`) are now accepted.
