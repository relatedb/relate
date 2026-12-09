### Fixed

- A list or map bound by a leading `WITH` and read inside a `reduce`,
  comprehension or per-row projection is no longer rebuilt at every
  evaluation: `WITH {k0: 0, …, k15: 15} AS m RETURN reduce(t = 0, x IN
  range(1, 1000000) | t + m.k1)` runs in about 0.12 s instead of about
  1.5 s (a 12× regression since 1.5.0). The constant is built once and
  shared; a `MATCH` `WHERE` still sees the literal list for seeks.
