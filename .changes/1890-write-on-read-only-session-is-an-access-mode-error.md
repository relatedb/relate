### Fixed

- A statement that writes, on a session that may not write (a read-only store or
  the READ access mode), is now refused with the access-mode error even when
  safe mode would also refuse its shape. `relate query --read-only --safe
  "CREATE (n)"` used to answer a `SafeModeViolation` syntax error and now
  answers `WriteOnReadOnlyAccessDatabase`, as `CREATE (n:X)` already did. A read
  shape safe mode refuses (an unbounded `MATCH ... RETURN`) is still a
  `SafeModeViolation`. `Connection::classify` runs nothing, so it no longer
  refuses a shape safe mode refuses to run: `CREATE (n)` classifies as a write.
