### Deprecated

- The misspelled aggregate spellings `stdev_pop` and `stdev_samp` are
  deprecated in favor of the GQL standard spellings `stdDev_pop` and
  `stdDev_samp`: still callable and executing identically to
  `stDevP`/`stDev`, but each call site now raises one `01N01`
  `FeatureDeprecationWarning` on `EXPLAIN`/`PROFILE` — any casing, any
  clause position, `CALL { … }` bodies included — and `SHOW FUNCTIONS`
  marks the two rows `isDeprecated` with the replacement in `deprecatedBy`
  (ADR-0918). `stDev`, `stDevP`, `stddev_pop` and `stddev_samp` are
  unchanged.
