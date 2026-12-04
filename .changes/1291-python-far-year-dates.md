### Fixed

- Python: a `date`, `localdatetime` or `datetime` with a year outside
  `1..=9999` (far years such as `+10000-01-01`, year 0, negative years) no
  longer raises `ValueError: year … is out of range`; it arrives as the
  engine's canonical ISO string.
