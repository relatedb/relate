### Changed

- Declared procedure parameter types are enforced on every call path, at
  both stages: a statically-typed computed argument (`CALL p(toString(1))`
  with `in :: INTEGER`) is refused at compile time, and a runtime value —
  a variable, a parameter, a column yielded by an earlier call — is
  refused per row with the typed `InvalidArgumentType` error
  (22G03/22N27), for local `DEFINE PROCEDURE`/`DEFINE FUNCTION` callables
  and registered/built-in procedures alike. Calls whose arguments satisfy
  the declared types keep running exactly as before (ADR-0917).
