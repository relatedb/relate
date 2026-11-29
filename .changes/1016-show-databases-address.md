### Changed

- `SHOW DATABASES` reports the served endpoint in its `address` column — the
  bound `host:port` of the Bolt (else HTTP) listener — instead of the fixed
  `localhost:7687`, and null on an embedded store that no surface serves.
