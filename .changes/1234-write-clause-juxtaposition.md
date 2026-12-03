### Fixed

- CREATE and MERGE patterns juxtaposing two node patterns (`CREATE (a)
  (b)`, `MERGE (a) (b)` — the pair at the pattern's head, tail or
  middle, the named-path spelling, a parenthesized unquantified group's
  body as the whole pattern) now fail with the reference engine's
  `Juxtaposition is currently only supported for quantified path
  patterns` instead of being accepted and silently executing; the
  comma-separated forms (`CREATE (a), (b)`) and every legal write
  spelling are unchanged.
