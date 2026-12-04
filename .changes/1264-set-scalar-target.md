### Fixed

- A property `SET`/`REMOVE` (or any property read) on an `UNWIND`/`FOR`
  variable whose list literal's elements are all one statically-known
  non-map kind — `UNWIND [1] AS t SET t.x = 1`, `FOR t IN ['a'] SET t.x = 1` —
  is now rejected at compile time (`InvalidArgumentType: property access
  on a non-map value`), matching the reference engine, instead of being
  silently accepted when no row reaches the write. Map, null, temporal
  and dynamically-typed sources are unchanged.
