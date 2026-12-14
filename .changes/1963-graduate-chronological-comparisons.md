### Added

- The Cypher 25 chronological comparison operators `IS [NOT] BEFORE`,
  `IS AFTER`, `IS SAME INSTANT` and `IS SAME REPRESENTATION` are part of
  the default dialect: they run with no preview opt-in, in the binary form
  and the simple-`CASE` `WHEN IS …` form, comparing same-family temporal
  instants by instant or representation — mixed families, non-temporals
  and `Duration` answer `null` for `BEFORE`/`AFTER` and `false` for the
  `SAME` forms, inverted by `NOT` (ADR-0922).

### Changed

- The `chronological-comparisons` preview feature no longer exists. A
  `RELATE_PREVIEW` value, `--preview` flag or `relate.yaml` `preview:`
  entry that names it now fails the open as an unknown feature; remove
  the name.
