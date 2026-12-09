### Changed

- Nested bodies (`CALL {}`, `COLLECT {}`, `EXISTS {}`, `COUNT {}`, and so local
  functions and procedures) no longer build or copy a VALUE-definition scope on
  every pass when no VALUE definitions exist: the body borrows its imports
  instead, recovering most of a ~10% per-call slowdown that arrived with GQL
  VALUE definitions.
