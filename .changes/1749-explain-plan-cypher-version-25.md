### Changed

- `EXPLAIN` and `PROFILE` plans now report `25` in `args.version` and the `Cypher 25` header of `string-representation`, matching the language version the statement ran under (it reported `5` before). `CYPHER 5` is still refused.
