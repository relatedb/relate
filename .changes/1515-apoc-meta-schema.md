### Added

- `apoc.meta.schema()` — the APOC meta-schema map Neo4j's MCP server
  (`mcp-neo4j-cypher`) reads for `get_neo4j_schema`: one map keyed by
  label and relationship type with exact counts, inferred property types
  and the catalog's index/constraint flags (ADR-0846). The `config` map
  is accepted and ignored.
