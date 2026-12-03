### Fixed

- A map-form SET (`SET n = <expr>` / `SET n += <expr>`, MERGE's
  `ON CREATE`/`ON MATCH SET` included) whose right-hand side can never be
  a map is now rejected at compile time, matching Neo4j: `Type mismatch:
  expected to be MAP, NODE or RELATIONSHIP but was 'INTEGER'` for a
  literal-typed source such as `1/0` or `'x'`, and `... but was 'ANY'`
  for a property read off a node or relationship (`SET n = h.lbl`).
  Previously these failed only at runtime, or silently did nothing when
  the target was null. Sources that can be a map (parameters, map
  variables, `properties(m)`, map projections) are unaffected.
