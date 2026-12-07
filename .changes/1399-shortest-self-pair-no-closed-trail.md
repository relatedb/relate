### Fixed

- `SHORTEST k`, `SHORTEST k GROUPS` and `ANY k` between a node and itself
  no longer hang when no closed trail runs through the node (for example a
  node attached to a dense part of the graph by a single relationship); the
  query returns at once, and when a closed trail does exist the search starts
  at its length.
