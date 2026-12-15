### Fixed

- `relate extension install` from the signed first-party channel now admits
  `relate-codec/1` folder codec packages (such as `storage-codec-structured`)
  alongside MCP command packages (`2025-06-18`) instead of refusing them
  pre-download with a protocol mismatch.
