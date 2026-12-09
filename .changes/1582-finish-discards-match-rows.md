### Fixed

- A read query ending in `FINISH` no longer collects the rows it discards:
  `MATCH (a), (b), … FINISH` over a large Cartesian product now completes
  with an empty result instead of a resource-limit or expression-cap error.
  Rows are still produced, so errors they raise and writes before `FINISH`
  are unchanged.
