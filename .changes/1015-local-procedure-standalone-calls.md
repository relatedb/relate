### Fixed

- A standalone call to a local procedure (`DEFINE PROCEDURE`, behind
  `RELATE_PREVIEW=local-callables`) returns the procedure's columns: `CALL p(1)`
  and `CALL p(1) YIELD *` no longer return an empty result, and `CALL p` takes
  its arguments from same-named query parameters. Local calls also follow the
  call-site rules of registered procedures: `YIELD *` is for a standalone call
  only, a query cannot end with `CALL … YIELD`, an in-query call needs
  parentheses, and an aggregate cannot be a call argument.
  A literal argument that contradicts the declared parameter type is a
  compile-time `Type mismatch` error, as a contradicting literal default already
  is; `NULL` fits any type and an integer literal widens to `FLOAT`.
