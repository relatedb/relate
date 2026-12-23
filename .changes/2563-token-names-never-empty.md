### Changed

- A label, relationship type or property key that is empty or contains a null
  byte is now refused, as Neo4j does (ADR-1027): `CREATE (:``)`, `n.`` ` and every
  other spelling in the query text fail as a syntax error (`42I11`) at the
  name, reads included, and so does an empty key in a bound map (`SET n += $m`,
  `CREATE (n $m)`). Map-literal keys, aliases and `n[$k]` stay accepted, and a
  store that already holds an empty token still opens and reads. **Breaking:**
  a statement or dump that named an empty token ran before and now fails.
