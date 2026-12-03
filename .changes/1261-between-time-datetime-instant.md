### Fixed

- `duration.between`, `duration.inSeconds` and `duration.inDays` over a
  `time` and a `datetime` now read the time on the datetime's date at its
  own offset and answer the instant difference:
  `duration.between(time('10:00Z'), datetime('1999-12-31T23:59:59-05:00'))`
  is `PT18H59M59S`, not `PT-5H-1S`.
