### Fixed

- `LOAD CSV` now rejects a character after a quoted field's closing quote
  (`"d"e`), as Neo4j does, instead of loading the malformed field. Only
  the field terminator or a record break may follow the closing quote.
