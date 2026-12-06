### Fixed

- `point.withinBBox` answers `null` when an argument is not a point — a string, a number, a list or a map, in any of the three slots — as Neo4j does, instead of raising a type error. A stored value that cannot be a point (a string property, a missing one) now simply fails the predicate, with and without a POINT index.
