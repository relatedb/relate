### Changed

- Serve the nullable ascending first page from `RANGE` buckets when `SKIP` is a literal or `$param` that resolves to zero for this execution, so `ORDER BY n.p SKIP 0 LIMIT k` no longer scans the whole label (ADR-1020).
