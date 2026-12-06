### Added

- `Connection::commit_cancellable(&CancelToken)`: a `commit` a clone of the token can stop from another thread. It reaches the commit-time property-existence re-check (the one commit step that scales with the data, run only by a transaction that wrote a violation), which rolls the transaction back and answers `Error::Cancelled`; the WAL flush is not interruptible.

### Fixed

- The commit-time existence re-check of an explicit transaction (ADR-0797) is bounded by the connection's statement timeout (`Error::TimedOut`) and its id list is charged to the workspace budget, so a large label can no longer hold a commit and its memory unbounded.
