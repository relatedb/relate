### Added

- `CALL { … } IN TRANSACTIONS` may now sit directly in a statement block
  carrying `VALUE` definitions (ADR-1042): the definitions evaluate once
  at block entry, ahead of the batched call, bindings cross the batch
  boundary as imports, and a definition inside the call body observes
  earlier batches' committed writes.

### Fixed

- `labels(n)` and label predicates (`n:Label`) answer the store's live
  labels after a `CALL { … }` or `CALL { … } IN TRANSACTIONS` body
  mutated the entity in the same statement, instead of the bound
  value's cached snapshot; a label predicate on a node the current
  batch deleted refuses with the shared deleted-entity error, matching
  the other entity reads.
