### Changed

- `EXPLAIN` and `PROFILE` of a vector or fulltext `SEARCH` now name the index
  the candidates come from in the plan details — `(n:Msg), SEARCH VECTOR INDEX
  embeds, strategy: Walker`, `SEARCH FULLTEXT INDEX <name>`, or `SEARCH COMBINE
  (…)` — so the line no longer reads like a plain label scan. The operator
  name (`NodeByLabelScan`) and the query's behaviour are unchanged.
