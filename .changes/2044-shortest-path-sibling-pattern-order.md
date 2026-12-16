### Fixed

- Comma-separated `MATCH` clauses combining endpoint patterns with
  `shortestPath()`, `allShortestPaths()`, or selective keyword path
  selectors (`ANY`, `ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST k`) now order
  sibling endpoint patterns ahead of the selective path search so distinct
  endpoints no longer raise a spurious `ShortestPathCommonEndNodes` error.
