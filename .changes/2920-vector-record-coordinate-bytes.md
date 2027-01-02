### Fixed

- Vector similarity search over a large collection is faster again. Reading a
  vector property back out of a node's packed record no longer parses JSON
  and validates every coordinate twice; the record holds the coordinate bytes
  and the read is one copy (ADR-1087). On 30 000 nodes of 1024 `FLOAT32`
  coordinates the exact sweep returns to about 1.3 to 1.7 times its former
  time from about 5 times, and the binary-companion search to its former
  time from about 4 times. Results are unchanged.
