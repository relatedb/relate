### Fixed

- `YIELD … WHERE` on a local procedure call (`DEFINE PROCEDURE`, behind
  `RELATE_PREVIEW=local-callables`) filters the yielded rows instead of failing
  with "not supported yet". The `WHERE` sees the yielded columns and the outer
  row; `OPTIONAL CALL` keeps the outer row when the filter removes every yielded
  row.
