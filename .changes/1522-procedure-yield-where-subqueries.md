### Fixed

- Procedure `YIELD` bindings (aliased and unaliased) are now visible inside
  `EXISTS`, `COUNT`, and `COLLECT` subqueries in a `CALL ... YIELD ... WHERE`
  clause instead of failing with `UndefinedVariable` (REL8-2509).
