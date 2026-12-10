### Fixed

- A read-only `CALL { }` subquery whose result feeds a `WITH`/`RETURN` now pulls
  its outer rows one at a time instead of collecting them first, so peak memory
  no longer grows with the number of outer rows. `UNWIND range(1, 1600000) AS i
  CALL (i) { RETURN i * 2 AS x } RETURN sum(x)` peaks at about 20 MB instead of
  about 366 MB; the answer, `PROFILE` row counts and the writing-body behaviour
  (which still runs after its input is complete) are unchanged (ADR-0555).
