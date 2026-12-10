### Added

- Reopened the `path-concatenation` preview flag (`RELATE_PREVIEW=path-concatenation`,
  `--preview path-concatenation`, `OpenOptions.preview`, or `relate.yaml`) for
  path concatenation (`p1 || p2`, ADR-0637, ADR-0756); mismatched boundary nodes
  now report GQLSTATUS `22G0Z` (`ArgumentError`).
