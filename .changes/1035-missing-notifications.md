### Added

- A relationship type list written with the deprecated `|:` separator
  (`MATCH (n)-[:R|:T]->()`) now raises a `01N01` deprecation notification
  (`':R|:T' is deprecated. It is replaced by ':R|T'.`), under `EXPLAIN` and
  `PROFILE` (a plain run carries no statement-scoped notification).

### Fixed

- A `MATCH` with one pattern disconnected from an otherwise connected group
  (`MATCH (a)-->(b), (b)-->(c), (x)-->(y)`) now raises the `03N90` cartesian
  product notification; before, any two patterns sharing a variable silenced it.
- An `ANY`/`SINGLE` predicate over `nodes(p)`/`relationships(p)` of a
  `shortestPath` pattern now raises the `03N92` exhaustive-search notification.
