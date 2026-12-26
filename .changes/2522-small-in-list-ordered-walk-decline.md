### Changed

- Decline full ordered ID and `RANGE` index walks for small `IN` lists so point lookups serve bounded `ORDER BY ... LIMIT` pages without scanning the label.
