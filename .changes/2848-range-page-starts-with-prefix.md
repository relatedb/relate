### Changed

- An ascending `ORDER BY n.s … LIMIT` page under `n.s STARTS WITH 'p'`
  now starts reading the range index at the prefix instead of at the
  column's first key, so `MATCH (n:N) WHERE n.s STARTS WITH 'p' RETURN n.s
  ORDER BY n.s LIMIT k` reads about `k` candidates rather than the whole
  index (4 091 node reads fall to 2 on a 4 096-row fixture). Answers are
  unchanged; the `STARTS WITH` predicate still filters the page.
