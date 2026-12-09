### Fixed

- A keyword-spelled variable such as `limit`, `skip` or `order` now parses as the test operand of a simple `CASE`:
  `WITH 1 AS limit RETURN CASE limit WHEN 0 THEN 0 ELSE 1 END` returns `1` instead of a syntax error, matching Neo4j.
