### Fixed

- An updating query without `RETURN` whose pipeline carries an in-query
  procedure call (`CALL db.ping() YIELD success CREATE (:Z)`) now returns
  no rows, matching the reference engine, instead of leaking the call's
  yielded columns and the update's bound variables as the statement
  result; queries concluding in the call itself, or with a `RETURN` after
  the update, are unchanged.
