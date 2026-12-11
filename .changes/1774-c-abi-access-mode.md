### Added

- The C ABI gains `relate_conn_set_access_mode` and `relate_conn_access_mode`: a sticky connection access mode. Under `RELATE_ACCESS_READ` a writable connection refuses every writing statement at admission with an error result `Neo.ClientError.Statement.AccessMode` (`42N02`); a read-only open's own refusal is never lifted (ADR-0887).
