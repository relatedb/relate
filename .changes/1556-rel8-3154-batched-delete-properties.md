### Fixed

- Reading a node or relationship after an earlier `CALL { … } IN
  TRANSACTIONS` batch deleted it no longer fails with an internal
  "has no store entry" error: `properties()`, `keys()` and `{.*}` return
  the empty map, property reads return `null`, `labels()` returns an
  empty list and `type()` returns `null`, matching Neo4j. Reading an
  entity deleted earlier in the same transaction still raises
  `DeletedEntityAccess`.
