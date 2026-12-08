### Changed

- The API docs now say how the two store forms share: a native directory store
  admits one writer plus read-only readers, while a `.rl` bundle admits one
  process at a time, so a read-only open beside a live writer fails with
  `storage locked: <path>`. Choose a directory store when a reader must run
  beside a long-lived writer.
