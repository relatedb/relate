### Fixed

- An aggregate in a MATCH `WHERE` beside a quantified path pattern is now a
  compile-time `InvalidAggregation` error, matching the reference engine,
  instead of a deferred execution error (or a silent empty result on an
  empty graph) — e.g. `MATCH (:Genre)-[:IN_GENRE*2]-(n:Person) WHERE
  (count(*) > 1) OR true RETURN n.name`
