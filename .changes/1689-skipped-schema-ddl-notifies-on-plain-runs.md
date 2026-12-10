### Fixed

- A plain `CREATE … IF NOT EXISTS` of an index or constraint that was skipped
  because an existing object holds the name or schema, and a `DROP … IF
  EXISTS` of a missing one, now report their `IndexOrConstraintAlreadyExists`
  / `IndexOrConstraintDoesNotExist` notification on every surface, as their
  `EXPLAIN` already did, instead of returning an empty list (ADR-0876).
