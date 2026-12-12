### Changed

- A local `LOAD CSV` with no CSV directory configured now says how to enable
  local files: `LOAD CSV file unavailable: local files are not enabled; set a
  directory with --load-csv-dir DIR or RELATE_LOAD_CSV_DIR` (it was only
  `LOAD CSV file unavailable`). Every other `LOAD CSV` denial keeps its text.
