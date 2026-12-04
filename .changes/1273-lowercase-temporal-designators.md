### Fixed

- The temporal string constructors accept the lowercase date-time
  separator and zone designator, matching the reference engine:
  `localdatetime('2024-02-29t10:15')` and `datetime('2024-02-29T10:15z')`
  now parse (the values render in the uppercase spellings), as do the
  compact bodies and the numeric offsets beside a lowercase separator.
  A trailing tail after the zone designator (`time('10:15Zjunk')`) is
  now rejected instead of silently accepted.
