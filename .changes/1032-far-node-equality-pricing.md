### Fixed

- A graph expansion into a labelled node with inline equality filters
  (`MATCH (e)<-[:MENTIONS]-(r:Memory) WHERE r.current = true AND
  r.user_id = 'u0'`) no longer rebuilds the whole equality bucket for every
  input row; the per-row cost is bounded by the frontier, up to 37× faster
  on a 10,000-row bucket.
