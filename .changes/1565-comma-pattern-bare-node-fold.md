### Changed

- A comma-separated `MATCH` whose bare node part is reused by a
  relationship part (`MATCH (f:Person), (f)-[:FOLLOWS]->(p:Person)`) now
  plans as the single relationship pattern it means, so the aggregate path
  fold answers it like the one-pattern spelling instead of the walker
  emitting every binding into the aggregate (about 2x faster on a
  200k-edge graph, far more on a 2.4M-edge one).
