### Added

- The Swift client can end a running statement from another thread: `Connection.canceller` is a `Sendable` `ConnectionCanceller` whose `cancel()` stops the running statement with the engine's cancellation error and does nothing between statements. The new C symbols need the XCFramework rebuilt (ADR-0906, REL8-195).
