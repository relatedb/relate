### Fixed

- A parse error now reports its position as data, like any other located
  error: `Error::span()` and `position()` are set, and the CLI envelope and
  the Bolt, HTTP, FFI and Python error details carry `line`, `column` and
  `offset`. The CLI envelope keeps its `source` line, and the source excerpt
  and caret print once. An error at the end of the statement now points just
  past the last token instead of `line 0, col 0`, and no longer repeats that
  position in its text.
