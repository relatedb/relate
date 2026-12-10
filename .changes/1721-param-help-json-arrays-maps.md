### Fixed

- `relate --help` now says `--param N=V` parses `V` as JSON including
  arrays and maps, not only scalars. The flag already bound
  `--param 'p=[1,2]'` and `--param 'p={"a":1}'`; only the help text was
  wrong.
