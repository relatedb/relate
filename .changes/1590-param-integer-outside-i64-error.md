### Fixed

- A JSON parameter integer outside the INTEGER range (for example
  `18446744073709551616` or `-9223372036854775809`) is now an `integer exceeds
  i64 range` error on the CLI, HTTP, MCP, FFI and WASM surfaces. It used to
  bind silently as a lossy FLOAT once past `u64`. Write `1e20` or
  `100000000000000000000.0` for a FLOAT.
