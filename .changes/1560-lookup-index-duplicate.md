### Fixed

- Duplicate `CREATE LOOKUP INDEX` statements (for example,
  `CREATE LOOKUP INDEX l FOR (n) ON EACH labels(n)`) now fail with
  `EquivalentSchemaRuleAlreadyExists` (`22N70`) instead of silently
  succeeding alongside the default node and relationship lookup indexes;
  `IF NOT EXISTS` stays a no-op and default lookup name collisions fail
  with `22N71`.
