### Changed

- `SHORTEST`, `ALL SHORTEST`, `ANY SHORTEST` and the counted selectors over a
  1-hop quantified path pattern with a group-level `WHERE`, between two
  bound or seekable endpoints, now run on the shortest-path route instead of
  falling back to the exhaustive walker, when the `WHERE` and the pattern's
  inner predicates are comparisons and boolean connectives over literals and
  properties (they cannot raise). Answers are unchanged; asymmetric
  predicates such as `u.age < v.age` are evaluated in the same
  `(head, tail)` orientation on every search direction. A `WHERE` that can
  raise (arithmetic, unary operators, functions, `IN`) and open-ended (fan)
  or same-node (loop) endpoints still use the walker, so errors surface
  exactly where they did.
