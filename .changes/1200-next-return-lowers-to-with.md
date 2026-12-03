### Fixed

- A `NEXT` chain whose stage ends in `RETURN` no longer holds and copies
  every intermediate row: `RETURN a, c NEXT RETURN count(*)` over many
  node rows is no longer refused under the retained-rows cap where the
  equivalent `WITH` passes. The boundary now lowers to a `WITH`
  (ADR-0766), so `EXPLAIN` and `PROFILE` show one pipeline with no `Next`
  stage link for such a chain.
