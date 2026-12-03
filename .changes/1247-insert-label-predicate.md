### Fixed

- A label predicate with a parenthesised label expression inside an INSERT
  property map — `MATCH (n1:Person) INSERT (c:Person {active: n1:(Movie)})`
  and the `n1:Movie&(Person)` spelling — now parses and runs as the
  reference engine answers it, instead of failing with the
  pattern-position `Invalid input '('`; the flat predicate INSERT always
  accepted and every CREATE spelling are unchanged. INSERT still rejects
  the grouping in a pattern's own label/type specs, and the check no
  longer misfires on an earlier clause's or a nested subquery body's
  grouped specs (a `CALL () { CREATE (c:(A&B)) INSERT (m:Person) }` body
  used to fail the same way).
