### Changed

- An ungrouped `count(x) > 0` / `count(x) >= 1` now answers at the first
  matched row whose `x` is non-null, the way `count(DISTINCT x) > 0`
  already did: both ask whether any row has a non-null value, so the
  boolean-count existence probe serves both spellings. One `:A` node with
  4,096 outgoing relationships reads 2 db hits instead of 4,097, and on
  the SF0.1 query-latency suite q21 drops from 36 to 6 db hits. Answers
  are unchanged; a counted expression, inline predicate or `WHERE` that
  can raise still runs the full aggregate, and `count(*)` — which counts
  rows, not non-null values — is untouched.
