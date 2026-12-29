### Changed

- Keep the ordered `RANGE` seek for short `IN` lists whose members are bound `$param` values or null, so `ORDER BY n.p LIMIT k` over `n.p IN [$a, $b]` no longer scans the whole label.
