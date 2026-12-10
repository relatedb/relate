### Added

- The GQL standard-deviation spellings `stddev_samp` and `stddev_pop` are
  part of the default dialect: aliases of `stDev` and `stDevP`, with the
  `DISTINCT`/`ALL` set quantifiers, callable with no preview opt-in and
  listed by `SHOW FUNCTIONS` as aggregating functions (ADR-0873).
