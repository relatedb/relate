### Fixed

- An interpolated string with an unescaped `}` in its literal text
  (`s"{1}}"`) is now a syntax error, like Neo4j, instead of keeping the
  brace. Write `\}` for a literal closing brace.
