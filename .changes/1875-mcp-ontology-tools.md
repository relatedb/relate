### Added

- MCP `get_ontology` tool (`format`: `"yaml"` default or `"json"`, returning
  `null` when unset) under the `ontology` preview opt-in, plus a separate
  `ontology-tools` preview opt-in (`PreviewFeature::OntologyTools`) gating
  `--tools off|list|search` on `relate serve --mcp` (ADR-0912): `list`
  (default when `ontology-tools` is enabled) projects Ontology Graph Spec
  2.0.0 tools directly into `tools/list` and `tools/call` with stdio
  `notifications/tools/list_changed`, and `search` exposes progressive
  discovery via `search_tools`, `run_read_tool`, and `run_write_tool`,
  enforcing strict parameter validation and read/write safety gates across
  stdio and streamable HTTP.
