### Added

- A binary vector companion for node vector indexes (ADR-0424, experimental,
  off unless `RELATE_VECTOR_COMPANION=on`): a vector `SEARCH` over a
  BINARY-quantized index estimates every vector's score from a derived 1-bit
  code and reranks the best candidates exactly, so returned scores are the
  exact scores while recall is approximate. `vector.default_search_expansion_factor`
  sets the rerank width. `PROFILE` reports the path as `VectorScanCompanion` (the
  `companion` count of `ClauseMetrics::vector_scan`) beside `VectorScanMatrix` and
  `VectorScanValue`, and the plan document (`relate.plan/v1`: Python, the C ABI
  and the clients, MCP) carries it as `actual.vector_scan.companion` (Java:
  `PlanVectorScan.companion`).
