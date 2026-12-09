### Fixed

- `EXPLAIN` and `PROFILE` name a POINT-index start: a `point.distance` or
  `point.withinBBox` window served by the label's POINT index now plans as
  `NodeIndexSeekByRange` with a `POINT INDEX …` details line and the window's
  own row estimate, instead of a `NodeByLabelScan` priced at the whole label.
  The eager-aggregation and estimation-miss notices that read that estimate no
  longer fire for the statement.
