### Changed

- The tz database's single-word names (`Japan`, `CET`, `Iran`, `Cuba`) are
  now named zones like `Europe/Berlin`: a zoned value keeps the name
  through Bolt (DateTimeZoneId), the C ABI, the Python and push surfaces
  and checkpoints, renders it in brackets (`+09:00[Japan]`), answers it
  as `.timezone`, and compares by it. `EST`, `MST` and `HST`, which Neo4j
  refuses as regions, are now refused with the unknown-timezone error
  instead of resolving (ADR-0856).
