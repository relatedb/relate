### Added

- The JavaScript and Python clients can end a running statement from another thread: JavaScript gains `Connection.cancel()` (ends the statement a `queryAsync` is running), and Python gains `Connection.cancel()`, the one connection method callable off the opening thread. A cancel between statements does nothing (ADR-0906, REL8-195).
