### Fixed

- A `WHERE id(n) IN [...]` (or `elementId(n) IN [...]`) list that carries a
  `null` — the shape a list assembled from optional matches produces — now
  seeks the non-null ids instead of scanning the label: a 4,096-node label
  reads one node for `id(n) IN [4095, 4095, null]` and none for
  `id(n) IN [null]`, where both read all 4,096 before. A non-null member the
  id conversion cannot read (a fractional float, a foreign elementId) still
  declines to the scan.
