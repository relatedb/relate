### Notes

- Behind the `physical-plan` preview, single-node ordered distinct facets
  (`MATCH (n:L) [WHERE …] RETURN DISTINCT n.k ORDER BY n.k [ASC|DESC] [SKIP s] [LIMIT l]`) and distinct counts
  (`MATCH (n:L) [WHERE …] RETURN count(DISTINCT n.k)`) over a RANGE-indexed label lower to `DistinctKeyScan` under
  `ChooseAccess` (ADR-1083 S5), streaming one live representative per key in key order with open-time eligibility
  checks, `USING SCAN` pruning, and scan-backed `Distinct` / `CountDistinct` fallbacks.
