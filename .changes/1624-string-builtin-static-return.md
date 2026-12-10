### Fixed

- A string-returning builtin (`toUpper`, `toLower`, `upper`, `lower`,
  `trim`, `ltrim`, `rtrim`, `btrim`, `replace`, `substring`, `left`,
  `right`, `normalize`) used where a boolean
  or a number is required now fails at compile time with the type-mismatch
  error, as Neo4j does, instead of answering per row (`WHERE toUpper(n.x)`
  and `toUpper(n.x) * 2` on a store with no matching rows no longer return
  an empty result).
