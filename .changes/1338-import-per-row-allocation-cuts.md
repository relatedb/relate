### Notes

- `relate import` spends less per row: property names are borrowed instead of
  cloned, the per-label and per-type counters allocate once per distinct
  name, and the id map, group table and key interner use a fast
  non-cryptographic hash. On a 5.4M-node, 9.4M-relationship Parquet import
  the parse-and-coerce pass drops about 30% and the whole import about 8%,
  with the same store bytes and the same peak memory.
