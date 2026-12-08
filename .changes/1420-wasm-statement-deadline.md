### Added

- The WebAssembly package gains `RelateDb.setStatementTimeout(ms)`: a statement
  past its budget ends with a `query timed out` error and the database stays
  usable, so a host can stop one statement without terminating the worker. The
  deadline is checked as the engine works, so a statement ends at its next
  check, not mid-instruction.
