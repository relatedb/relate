### Fixed

- `EXISTS { ... }` and `COUNT { ... }` bare-pattern shorthands now accept path
  selectors, path modes, and named path variables without a leading `MATCH`
  (e.g. `EXISTS { SHORTEST 1 (a)-->+(b) }`, `COUNT { pt = (a)-[]->(b) }`).
- Unquantified parenthesized path patterns juxtaposed with a quantified path
  pattern (e.g. `MATCH ((a)-->(b)) ((x)-->(y))*`) are now accepted.
