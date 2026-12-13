### Added

- `OpenOptions::create` (Rust), `relate_database_open_with_create` (C
  ABI) and `connect(..., create=...)` (Python) decide whether a writable
  open may create the store it names and whether it may adopt one that
  is already there: `MustExist` never creates — a missing store fails
  with the typed `StoreNotFound` refusal instead of an empty store
  minted by the read — and `MustNotExist` creates only, atomically, so
  of concurrent first opens exactly one wins (ADR-0890).

### Changed

- An exclusive-create refusal — a `MustNotExist` open onto an existing
  store, and a clone, snapshot or restore destination that already
  exists — now reports the error kind `StoreAlreadyExists` instead of
  `StorageError`. The message text and the DB-API exception class are
  unchanged.
