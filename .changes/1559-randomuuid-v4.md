### Fixed

- `randomUUID()` now generates RFC 9562 version-4 UUID strings (122 random
  bits, version nibble `4`, variant digit `8`–`b`) matching Neo4j, instead
  of version-7 UUIDs: `substring(toString(randomUUID()), 14, 1)` now
  returns `'4'`. The 36-character lowercase hyphenated `STRING` return
  format and `uuid()` (native `UUID` value, version 7) are unchanged.
