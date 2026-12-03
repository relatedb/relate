### Fixed

- `toUpper`, `toLower`, `upper` and `lower` now reject an argument that is
  statically known not to be a string — a literal or a constant
  expression such as `1`, `true`, `['a']` or `1 + 2` — at compile time,
  matching Neo4j: `Type mismatch: expected String but was Integer`, a
  syntax error. Previously the call was checked only when a row reached
  it, so a statement over an empty match (`MATCH (n:Nope) RETURN
  toUpper(1)`) silently returned no rows, and an evaluated call raised a
  runtime type error. Arguments whose type only the data decides
  (properties, variables, parameters) keep the runtime type error.
  `char_length()`'s compile-time rejection, and the `=~` operand and
  temporal-pattern rejections, now render the same sentence with the
  type spelled `Integer` rather than `INTEGER`.
