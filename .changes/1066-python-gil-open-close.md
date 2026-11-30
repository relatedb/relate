### Fixed

- Python threads no longer stall while a store opens or closes: the
  binding releases the GIL around the open behind `relate.connect()` and
  `reset()`, the checkpoint behind `flush()` and `close()`, and the
  in-memory-graph teardown at `close()` — previously every other Python
  thread in the process stopped for the whole of those calls (~0.4 s each
  on a tens-of-thousands-of-nodes store).
