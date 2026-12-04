### Fixed

- The builtins whose statically-known wrong-typed argument the reference
  engine refuses during semantic analysis are now refused before running,
  with the reference's own sentence — `Type mismatch: expected <Expected>
  but was <Actual>`, a syntax error: the trim family, `split`,
  `left`/`right`/`substring`, `replace`'s string positions, `normalize`'s
  input, `size`, `abs`/`sign`/`sqrt`/`ceil`/`floor`/`round`, `head`/`tail`,
  `labels`/`startNode`/`endNode`/`nodes`/`relationships`,
  `toInteger`/`toBoolean` (everything but a list) and `isEmpty` — and the
  argument shapes beyond the literal: a pattern-bound entity (`toUpper(r)`,
  `labels(n)`), a variable carrying a statically-known kind (`WITH 1 AS x
  RETURN toUpper(x)`, an `UNWIND` element), another call's declared return
  (`toUpper(date())`), and a bound parameter (`toUpper($p)` with p = 1,
  the sentence naming the parameter). Previously every one of those
  failed per row — or, over an empty match, silently returned no rows.
  Arguments whose type only a row decides (a property read, a
  runtime-typed variable, a parameter-driven `UNWIND`) keep the runtime
  type error, as does `reverse(1)` and `toUpper(timestamp())`, which the
  reference engine also answers only at runtime.
