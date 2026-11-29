### Fixed

- A `COLLECT { … }` subquery used as a predicate (`WHERE`, `FILTER`, a
  boolean operand) is now the compile-time list-to-boolean type error a
  list-returning builtin already was, instead of coercing silently.
- On the `system` database, a procedure call composed with `SHOW INDEXES`
  or `SHOW CONSTRAINTS`, and `SHOW CURRENT GRAPH TYPE` composed with any
  other command or `CALL` (whether `USE system` or the session routes the
  statement), are now rejected instead of running.
