### Fixed

- A call to a function that does not exist (`RETURN foo()`) now reports its
  position: `Error::span()` and `position()` are set, and the CLI envelope
  and the Bolt, HTTP, FFI and Python error details carry `line`, `column`
  and `offset`, as they already do for an undefined variable. The error
  text and class are unchanged.
