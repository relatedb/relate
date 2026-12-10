### Fixed

- Java client: a `String` containing a lone surrogate now throws
  `IllegalArgumentException` (cause `CharacterCodingException`) when
  passed as a query parameter value, list element, nested map key,
  parameter name, query text, store uri, clone destination, or
  namespace name, instead of silently crossing the C ABI with the lone
  surrogate rewritten to `?`. An interior NUL in any of those
  NUL-terminated crossings now refuses the same way instead of
  silently truncating at it (parameter string values still bind
  interior NULs whole). JNA's marshaling charset is pinned to UTF-8 at
  load, and a null in any caller-typed crossing (parameter name, query
  text, store uri, namespace name) refuses client-side instead of
  surfacing an engine-shaped error.
