### Fixed

- Python binding: a `str` containing a lone surrogate (such as
  `os.fsdecode` on non-UTF-8 bytes) now raises `UnicodeEncodeError`
  when passed as a query parameter value, map key, or parameter name,
  instead of silently storing U+FFFD replacement characters or raising
  `ProgrammingError: ... keys must be strings, got a key of type 'str'`.
