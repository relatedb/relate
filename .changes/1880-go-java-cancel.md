### Added

- The Go and Java clients can end a running statement from another goroutine or thread: Go gains `Connection.Cancel`, `QueryContext` and `QueryParamsContext` (a cancelled context ends the statement), and Java gains `Connection.cancel()`. A cancel between statements does nothing (ADR-0906, REL8-195).
