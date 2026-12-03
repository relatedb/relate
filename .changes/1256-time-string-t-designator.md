### Fixed

- `time` and `localtime` string arguments carrying the ISO 8601 `T`
  designator (`time('T101530')`, `localtime('T10:15')`) now parse, as the
  reference engine admits them; `localtime('T10:15')` returns `10:15` and
  `time('T101530')` returns `10:15:30Z`
