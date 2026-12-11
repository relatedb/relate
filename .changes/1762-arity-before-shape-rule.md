### Fixed

- A wrong-argument-count call to a function that also carries a shape rule now
  answers the arity rejection first, matching live Neo4j 2026.11.0: `RETURN
  length('a', 'b')` reports `InvalidNumberOfArguments: function requires one
  argument` (live: "Too many parameters for function 'length'") instead of the
  shape rule's `InvalidArgumentType: length() needs a path`. The shape-rule
  answer is unchanged for a call with the right count. (REL8-3114)
