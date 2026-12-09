### Fixed

- `CALL db.awaitIndex('<name>')` now runs: the procedure `SHOW PROCEDURES` listed
  failed with `ProcedureNotFound`. Indexes build synchronously, so an existing
  index returns at once with no rows, and a name no index carries fails with
  `NoSuchIndex`.
