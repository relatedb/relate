### Added

- Safe mode now refuses an unfiltered whole-store `MATCH (n)` (no label, property or `WHERE`) that directly feeds a `DELETE`, `DETACH DELETE`, `SET` or `REMOVE` of `n`, as a `SafeModeViolation` semantic error. `MATCH (n:Label) DETACH DELETE n` and `MATCH (n) WHERE … DELETE n` still run, and safe mode stays opt-in.
