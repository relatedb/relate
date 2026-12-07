### Changed

- Default vector SEARCH on a BINARY-quantized index (the DDL default) is the
  standard overfetch scan again: the RaBitQ prune keeps the best
  `expansion x limit` rows by estimated score and reranks those exactly,
  nothing after. Returned scores stay exact; the id set is approximate, and
  recall is set by `vector.default_search_expansion_factor`, now floored at
  24 (the stored Neo4j default 3.0 is raised to the floor). On real Cohere
  Embed v3 (100,000 x 1024 and 1,000,000 x 1024, 200 held-out queries)
  recall@10 measured 1.000 at the floor and recall@20 1.000 with a 0.95
  per-query minimum;
  unstructured and degenerate data recall is lower, and raising the factor
  trades scan work for recall (ADR-0801).

### Removed

- The companion's exact closing pass, its second population sweep, and the
  separation/rank-bound machinery — it cost about half the companion's time
  on real embeddings and the exact-top-k guarantee was not requested
  (ADR-0801; supersedes the default of ADR-0784).
