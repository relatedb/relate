### Notes

- A cross-surface parity gate runs one scenario set through the Rust API, the
  C ABI, HTTP and MCP and compares each surface's documented rows, result
  metadata and error codes with a committed reference the Rust API writes
  (ADR-1054). Bolt, the CLI, Python, the language clients and wasm follow in
  later slices over the same data files.
