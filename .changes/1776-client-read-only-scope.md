### Added

- Every language client gains a scoped read-only helper over the C ABI access mode: Go `Connection.ReadOnly`, Java `Connection.readOnly`, JavaScript `await conn.readOnly`, Swift `Connection.withReadOnly`, .NET `RelateConnection.ReadOnly`. A write inside the scope is refused at admission with `Neo.ClientError.Statement.AccessMode` (`42N02`) and the previous mode is restored afterwards (ADR-0887).
