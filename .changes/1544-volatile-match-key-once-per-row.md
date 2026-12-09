### Fixed

- A `MATCH` whose key is a nondeterministic expression
  (`MATCH (p:Person {id: toInteger(rand() * 1000) + 1})`) no longer
  matches nothing: the key is evaluated once per entering row instead of
  once for the index lookup and again for each candidate (ADR-0851).
