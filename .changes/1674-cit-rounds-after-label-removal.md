### Fixed

- Removing labels or deleting nodes inside a `CALL … IN TRANSACTIONS` batch no
  longer slows down subsequent rounds of the same statement; committed batches
  now advance the statement's snapshot pin so dead label postings reclaim
  immediately, and deferred label-index suspects under older concurrent pins
  skip re-checks until the snapshot horizon reaches their unlock timestamp.
