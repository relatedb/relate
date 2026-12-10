### Added

- `coll.zip` and the `coll.hasAnyOf`, `coll.hasAllOf` and `coll.hasNoneOf`
  collection functions now run with no preview opt-in, and `SHOW FUNCTIONS`
  lists them with the catalogue text Neo4j 2026.11 reports (ADR-0881).
  `coll.zip` zips two or more lists, padding shorter ones with `null`; the
  three `coll.has*` functions test list membership with `null` as an unknown
  value.

### Changed

- The `coll-zip` preview feature no longer exists. A `RELATE_PREVIEW` value,
  `--preview` flag or `relate.yaml` `preview:` entry that names it now fails
  the open as an unknown feature; remove the name.
