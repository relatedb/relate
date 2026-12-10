### Added

- The WebAssembly package gains `RelateDb.setCancelSignal(signal)`: a host
  thread that sets element `0` of a shared `Int32Array` ends the running
  statement with a `query cancelled` error, and the database stays usable, so
  a console's Stop control no longer has to terminate the worker. It needs a
  `SharedArrayBuffer` (a cross-origin-isolated page in a browser; Node, Deno
  and Bun need no headers), and the host clears the flag once the statement
  has settled.
