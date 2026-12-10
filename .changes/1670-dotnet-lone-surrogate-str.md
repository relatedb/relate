### Fixed

- .NET client: a `string` containing a lone UTF-16 surrogate (low, high or
  a reversed pair) now throws `ArgumentException` naming the offending
  parameter path when passed as a query parameter value, list element,
  map key, parameter name, or inside statement text, instead of silently
  storing U+FFFD replacement characters; valid surrogate pairs round-trip
  unchanged.
