### Fixed

- `PROFILE` now counts the node reads a fallback scan performs after a
  partial index lookup. A `WHERE` that ORs an indexed equality with an arm
  no index serves (`n.i = 1 OR true`, an unfiltered range) probed the
  equality, declined the union, then scanned every node while reporting only
  the probe's one read; it now reports the probe plus every scanned node.
  Answers are unchanged.
