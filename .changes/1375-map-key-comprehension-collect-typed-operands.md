### Fixed

- Map-literal key reads, list-comprehension and `tail()` elements, and
  `keys()` returns are typed at compile time, as in Neo4j:
  `RETURN {k: 'a'}['k'] * 2`, `RETURN {k: 'a'}.k * 2` and
  `WITH {k: 'a'} AS m RETURN m['k'] * 2` fail with `Type mismatch:
  expected Float, Integer or Duration but was String` before any row is
  read, instead of a run-time type error, and `[x IN ['a'] | x][0] * 2`,
  `tail(['a','b'])[0] * 2` and `keys({a:1})[0] * 2` name their element
  kind too. Variable keys, absent keys (null), heterogeneous lists and
  property-iterated inputs keep their per-row behavior.
- `collect()` over a property read lists every candidate element type in
  the mismatch sentence: `MATCH (n) RETURN collect(n.x) * 2` names the
  twenty-five `List<…>` kinds of the property domain where it named
  `List<T>`, for the direct form and an alias (`WITH n.x AS v RETURN
  collect(v) * 2`) alike. `collect(null)` and a parameter argument keep
  `List<T>`.
