### Fixed

- `relate clone` on a Neo4j dump (or any regular file that is not a `.rl`
  bundle) now fails with a typed, named refusal instead of the bare
  `io error: Not a directory`: a `.dump` source is recognised and the error
  names the import path (`relate pull` / `LOAD CSV`); any other regular file
  gets the format rule. (REL8-1745)
