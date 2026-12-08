### Added

- WASM: `execute(query, paramsJson, { readOnly: true })` runs one statement
  under the read access mode on a writable handle. A statement that would
  write is refused as an `error` in the envelope with no counters and no
  effect on the data, and the handle's mode is unchanged afterwards. An
  unknown option key is an error envelope (ADR-0816).
