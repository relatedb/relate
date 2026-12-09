### Added

- A statement rejected at a source position (the static expression checks)
  now reports where: the CLI, Bolt and HTTP messages end with the Neo4j
  `(line L, column C (offset: O))` suffix, the CLI adds the source line and a
  caret, and the position is structured data — `line`, `column`, `offset` in
  the CLI envelope, a `position` entry in Bolt and HTTP failures, the C ABI
  error shape, Python exceptions and the wasm envelope.
