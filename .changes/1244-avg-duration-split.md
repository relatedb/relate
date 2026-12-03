### Fixed

- `avg()` over `DURATION` values keeps the days/seconds split of its
  inputs, matching the reference engine: `avg([duration('P1D'),
  duration('PT36H')])` now answers `P1DT6H` (was `PT30H`), and
  `avg([duration('PT24H')])` answers `P1D`. `sum()` over durations and
  duration `*`/`/` are unchanged.
