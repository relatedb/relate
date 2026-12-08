### Fixed

- `CALL db.checkpoint()` now forces a checkpoint and yields
  `success, message`, instead of failing with `ProcedureNotFound` while
  `SHOW PROCEDURES` listed it. It runs as a whole statement outside an
  explicit transaction, so clients of `relate serve` can flush a store's
  files on demand (ADR-0839).
