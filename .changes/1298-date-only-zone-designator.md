### Fixed

- A `datetime` string that names its zone — `Z` designator, numeric
  offset, or bracketed zone — now names a time part too:
  `datetime('2024-02-29Z')` and its lowercase twin answer
  `Text cannot be parsed to a DateTime` (aligning with the reference
  engine), where they parsed as midnight in the named zone; the same
  rule rejects a zone beside an empty time part
  (`datetime('2024-02-29TZ')`), and the zone-less date-only body keeps
  its UTC-midnight reading
