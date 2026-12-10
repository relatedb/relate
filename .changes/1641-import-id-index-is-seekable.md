### Fixed
- `relate import` registers the id index it builds as a real index: id lookups on imported labels seek the index instead of scanning, and `CREATE INDEX IF NOT EXISTS` on the same property no longer conflicts.
