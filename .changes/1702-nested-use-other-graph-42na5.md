### Fixed

- A `USE` nested in a `CALL` subquery that names a graph other than the
  session's (`CALL { USE system … }` on a `neo4j` session) now fails with the
  42NA5 "Multiple graphs in the same query not allowed here" error, as ADR-0116
  states and Neo4j does, instead of routing the whole statement to the nested
  graph and answering a system-database clause error.
