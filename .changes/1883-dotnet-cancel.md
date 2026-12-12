### Added

- The .NET client can end a running statement: `RelateConnection.Cancel()` from another thread, and a `CancellationToken` passed to `QueryAsync` or `ClassifyAsync` now stops a statement that is already running (it surfaces as an `OperationCanceledException` carrying the engine's cancellation error), where before it applied only until the statement started (ADR-0906, REL8-195).
