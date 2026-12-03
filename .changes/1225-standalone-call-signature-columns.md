### Fixed

- A standalone `CALL` on an empty store answers its result columns from
  the procedure's signature: `CALL db.labels()` on a fresh store returns
  `columns: ['label']` with no rows — Python `Cursor.description` lists
  the column instead of `None`, the CLI envelope prints the column list —
  matching the `YIELD … RETURN` spelling. An empty column list still
  means a void procedure, never "no rows yet" (#1194).
