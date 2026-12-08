### Fixed

- A statement whose `CALL { … }` subquery only reads is now classified `r`
  instead of `rw` — `EXPLAIN`, Bolt, HTTP and every client report the body's
  access: a write in any branch (a `UNION` arm, a `NEXT` stage, a nested
  `CALL { … }`) still makes the statement a write, and `CALL { … } IN
  TRANSACTIONS` stays one. Surfaces that admit only reads, such as managed
  reads and the MCP read tool, now accept read-only subquery statements
  (ADR-0820).
