### Fixed

- A simple `CASE` evaluates its test expression once, not once per `WHEN`
  arm. `CASE rand() WHEN < 0.5 THEN … WHEN >= 0.5 THEN … END` could fall
  through to `ELSE` about a quarter of the time because each arm drew a new
  `rand()`; a test expression that calls a function, runs a subquery or
  holds an aggregate is now evaluated one time per `CASE` evaluation, as
  Neo4j does. Variables, properties, literals and parameters keep their
  existing plan.
