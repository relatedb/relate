### Added

- `relate import` declares an id column's type: `name:ID(Group){id-type:string}`
  (neo4j-admin's spelling), `name:ID(Group):string` and the `--id-type
  string|int` flag, so ids such as `007` keep their leading zeros. A header
  wins over the flag for its group; undeclared ids are still detected.

### Fixed

- `relate import` reads `:START_ID` and `:END_ID` as the type of their id
  group, so a relationship file that holds only digits matches string ids,
  and one bad endpoint no longer rejects every row.
