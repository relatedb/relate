### Changed

- `MATCH (n:L) WHERE … RETURN … ORDER BY n.p [DESC] LIMIT k` over a property
  with a range index now reads the index in key order and stops once the
  window is full, instead of scanning the whole label. It applies when the
  `WHERE` rejects a null `n.p` (a comparison, `IS NOT NULL`, `STARTS WITH`,
  an `AND`, or an `OR` whose every arm does) and the index's keys are all
  integers or all strings; every other shape keeps the label scan and the
  same answers.
