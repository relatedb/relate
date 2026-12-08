### Added

- EXPERIMENTAL, default off (ADR-0829): `--snapshot-format iceberg` (or `RELATE_SNAPSHOT_FORMAT=iceberg`) writes each checkpoint as an Apache Iceberg v2 table of nodes and relationships, readable by Iceberg engines from the store's directory. Compiled only in builds with the `iceberg-codec` feature, which the `full` bundle enables; other builds refuse to open an Iceberg store.
