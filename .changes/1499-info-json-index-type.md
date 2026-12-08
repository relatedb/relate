### Fixed

- `relate info --json` no longer reports a constraint-backed index's
  internal storage key as its `property` (`name#RANGE#project_name`);
  every index row now carries the bare property name (comma-joined for
  a composite index row) and the index kind in a new `type` field
  (`RANGE`, `FULLTEXT`, …), matching the table form and `SHOW INDEXES`.

### Removed

- `relate-catalog`'s `IndexDef::index_text` method, orphaned by the fix:
  the index schema text now renders through `index_schema_text` with the
  property from the one legacy-encoding decode
  (`IndexKindSpec::from_legacy_property`).
