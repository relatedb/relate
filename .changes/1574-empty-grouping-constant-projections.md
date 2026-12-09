### Fixed

- A constant projection beside an aggregate over no input rows with an
  explicit empty grouping (`UNWIND [] AS u RETURN 1 AS x, count(*) AS m
  GROUP BY ()`) now answers the constant (`x = 1`) instead of null.
