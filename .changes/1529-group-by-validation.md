### Fixed

- Cypher explicit `GROUP BY` validation now rejects invalid alias references,
  invalid grouping-key shapes, and ungrouped outer-scope references inside
  `EXISTS`/`COUNT`/`COLLECT` subquery expressions instead of accepting or
  misdiagnosing them.
