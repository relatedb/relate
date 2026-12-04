### Changed

- A BINARY-quantized vector index (the DDL default) is now served by the
  RaBitQ binary companion automatically: vector `SEARCH` keeps exact scores
  and recall@10 at or above 0.99 at the default rerank width, at a few
  percent of the stored vector memory; `RELATE_VECTOR_COMPANION=off` restores
  the exact scan (ADR-0780).
