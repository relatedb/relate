### Added

- The first-party `structured` folder codec
  (`extensions/relate-storage-codec-structured`, package
  `storage-codec-structured`): `relate -d DIR --snapshot-format structured`,
  or `relate -d DIR` on a folder whose `relate.yaml` declares
  `folder: {codec: structured}`, opens a folder of CSV files, line files (`.env`, `CODEOWNERS`) and JSON
  or YAML documents as a live, writable graph, mapped by the store
  ontology's own `extensions.data_source_tables` and
  `extensions.data_source_mappings` in the Ontology Graph Spec 2.0 shape:
  `identifying_properties` (or `identifying_columns`, read as the
  properties those columns map) key the nodes, and
  `from_node_identifier` / `to_node_identifier` join relationships as
  foreign-key cells or join-table rows. Writes go back as minimal edits —
  one cell, one appended or removed row — and untouched rows stay
  byte-identical. The codec refuses at commit: an edit the files cannot
  express (an unmapped label or property, two nodes with one key, a new
  row in a wildcard-glob table that names no `$file`) fails its own
  statement and nothing is written. Runnable example folders —
  three CSVs joined (`csv-people`), a CSV shop, `.env` + `CODEOWNERS`, npm
  workspaces, docker-compose and ontology documents as data — ship under
  the crate's `examples/`.
