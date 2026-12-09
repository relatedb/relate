### Fixed

- An empty interpolated string literal (`s""`, `s''`, `S""`, `S''`) now
  evaluates to the empty string instead of failing with
  `InvalidNumberOfArguments`, matching Neo4j (`RETURN s"" AS r` returns
  `""`).
