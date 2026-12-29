### Changed

- Answer `count(DISTINCT n.p)` with a range predicate on `n.p` from the `RANGE` index keys inside the window instead of scanning the label (ADR-1075).
