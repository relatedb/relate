### Fixed
- `USING INDEX n:L(p)` is accepted when the `WHERE` clause reads that property with `IS NOT NULL` (a range index serves it), instead of failing as an unfulfillable hint. `IS NULL` still cannot fulfil a hint.
