### Fixed

- A `SET`/`REMOVE` label on a target that is statically known not to be a
  node — `WITH 1 AS x SET x:Foo`, `UNWIND [42] AS x SET x:Foo`, a list or
  map literal, a relationship or path binding — now rejects at compile
  time (`SET labels() requires a node` / `REMOVE labels requires a node`),
  matching the reference engine, instead of being silently accepted when
  no row reaches the write. A target whose type only a row decides (a
  mixed or map-element `UNWIND`, a dynamic source, a parameter) now fails
  with the reference's runtime type error naming the found value —
  `type error: Expected to find a node but found Long(1) instead` —
  instead of a syntax-class message. A null target still skips the item.
