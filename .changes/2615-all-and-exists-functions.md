### Fixed

- Align `ALL(...)` and `EXISTS(...)` function-call parsing and validation with
  Neo4j: `RETURN ALL(...)` parses as the `ALL` set quantifier over a
  parenthesized expression, and `EXISTS(...)` with non-pattern arguments fails
  at compile time with `InvalidArgumentType` (`22G03`).
