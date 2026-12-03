### Fixed

- An unknown function name or a builtin call with the wrong number of
  arguments is now refused when the statement compiles, even when no row
  ever evaluates the call (`MATCH (n:Nope) RETURN toInteger()` used to
  return no rows). A map projection over a value that is not a map, node
  or relationship (`'x'{}`) is now a type error instead of an empty map —
  at compile time when the target is a statically known non-map.
