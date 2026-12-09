### Fixed

- `GROUP BY ()` directly before `NEXT` (or another contextual clause word
  such as `FILTER`, `LET` or `OFFSET`) now reads as the empty grouping set
  instead of failing with a parse error: `RETURN count(*) AS c GROUP BY ()
  NEXT RETURN c` returns `c = 1`.
