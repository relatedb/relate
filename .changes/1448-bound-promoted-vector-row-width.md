### Security

- Promoted vector properties in wide-column Parquet checkpoints are capped at
  64 KiB per row across newly promoted vector columns in one part, bounding
  transient Arrow decode-batch vector child slot allocations to at most 64 MiB
  per batch. Existing shards declaring wider promoted vector columns (such as
  from v1.6.0) remain readable by scaling decode batch size proportionally, while
  shards exceeding the decoded envelope remain rejected pre-decode (ADR-0086, ADR-0818).
