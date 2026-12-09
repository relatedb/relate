### Fixed

- `LOAD CSV` no longer refuses a file or remote body that holds malformed
  UTF-8: each malformed byte sequence reads as U+FFFD, as in Neo4j. Valid
  UTF-8 is unchanged.
