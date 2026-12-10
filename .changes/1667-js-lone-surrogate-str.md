### Fixed

- JavaScript client: a string containing a lone surrogate (an unpaired
  or reversed UTF-16 surrogate unit) now throws a `TypeError` when
  passed as a query parameter value, nested map key, or parameter name,
  or used as the statement text, instead of silently crossing as U+FFFD
  replacement characters.
