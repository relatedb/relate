### Fixed

- `LOAD CSV` now ends a record at a lone carriage return (`\r`) outside
  quotes, as Neo4j does, so a CR-only file loads one row per record
  instead of one row with `\r` inside its fields. `\r\n` and `\n` still
  break once each, and a `\r` inside a quoted field stays data.
