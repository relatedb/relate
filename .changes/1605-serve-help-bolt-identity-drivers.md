### Changed

- `relate serve --help` and `relate agent-context serve` now say that the
  official Java and Python drivers reject a Bolt server agent not starting with
  `Neo4j/` (the default is `Relate/<version>`), and `agent-context serve`
  lists a `--bolt 7687 --bolt-identity Neo4j/5.26.0` example.
