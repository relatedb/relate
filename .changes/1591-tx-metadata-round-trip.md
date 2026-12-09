### Fixed

- `tx.setMetaData` now attaches a map to the current transaction and `tx.getMetaData` reads it back, instead of always answering `{source: "cip230"}`. An explicit transaction keeps the map until commit or rollback, a second set replaces it, and an autocommit statement is its own transaction.
