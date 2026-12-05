### Fixed

- An aggregate in a projection item's boolean operand is now typed at
  compile time, matching the reference engine, instead of answering the
  absorbing-constant fold: `RETURN count(*) OR true` fails with
  `Type mismatch: expected Boolean but was Integer`, `sum`/`avg` name
  the `Float, Integer or Duration` union, `percentileDisc` `Float or
  Integer`, `stDev`/`percentileCont` `Float`, and `collect(n) OR true`
  answers the list coercion sentence. The typing carries through a
  `WITH` binding (`WITH count(*) AS c WHERE c OR true`) and subquery
  bodies; `min`/`max` keep their answers, and aggregate placements in
  `WHERE` keep the aggregation error. A statically-known list in a
  boolean position now answers one sentence however it arrived —
  `Coercion of list to boolean is not allowed. Please use
  `NOT isEmpty(...)` instead.` — where a builtin call (`WHERE tail([1])`,
  `WHERE keys(n)`) previously answered `invalid coercion. Cannot coerce
  LIST to BOOLEAN.`. The `tail`, `size`, `char_length` and `nullIf`
  arity rejections answer the reference's direction-split sentences —
  `Insufficient parameters for function 'tail'` / `Too many parameters
  for function 'nullIf'`, the canonical spelling however the name was
  written — where they previously answered `function requires one
  argument` / `nullif() requires two arguments`.
