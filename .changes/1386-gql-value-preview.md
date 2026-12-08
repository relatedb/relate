### Added

- GQL `VALUE` definitions (`VALUE x = <expr> [, ...]`) at the head of statement
  blocks and nested procedure specifications behind the `gql-value` preview flag
  (`RELATE_PREVIEW=gql-value`, `--preview gql-value`, `OpenOptions.preview`, or
  `relate.yaml`), exposing query-scoped constant bindings across `WITH`, `NEXT`,
  `UNION`, `WHEN`, and aggregations without grouping or `RETURN *` expansion
  (ADR-0811).
