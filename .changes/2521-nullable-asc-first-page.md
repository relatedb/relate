### Changed

- Serve single-key nullable ascending `ORDER BY n.p LIMIT k` first pages directly from complete `RANGE` index buckets without scanning the whole label when non-null postings fill the page (ADR-1020).
