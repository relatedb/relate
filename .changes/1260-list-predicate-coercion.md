### Fixed

- A list comprehension in a boolean position — a `WHERE` predicate root
  (`MATCH (n:Person) WHERE [x IN n.tags | 1] RETURN n.name`), a
  `NOT`/`AND`/`OR`/`XOR` operand, or `allReduce()`'s predicate — now
  rejects at compile time with the reference server's `SyntaxError`
  ("Coercion of list to boolean is not allowed. Please use
  `NOT isEmpty(...)` instead.") instead of being silently accepted and
  coerced per row; a list predicate whose type is only known per row (a
  variable, a parameter, a property read) keeps its runtime behavior.
