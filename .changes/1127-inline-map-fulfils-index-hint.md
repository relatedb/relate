### Fixed

- `MATCH (n:L {p: v}) USING INDEX n:L(p)` is accepted: the pattern's inline property map
  (and an element-pattern `WHERE`) fulfils the index hint like a clause `WHERE`.
  It was rejected as an unfulfillable hint.
