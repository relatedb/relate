### Fixed

- `EXPLAIN`/`PROFILE` of a label-less `MATCH (n)` driven by a `SEARCH`
  clause no longer reports the spurious `AllNodesScan` notification —
  the scan starts from the index, so the add-a-label remedy changed
  nothing in cost (gh#1136).
