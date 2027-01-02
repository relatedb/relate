### Changed
- Graduate `PhysicalPlan` admission uniformly across cached and uncached (`PROFILE`) statements (ADR-1083 S7).
- Seed ordered range index walks from planner-folded inline property equalities (`WHERE n.k = v` / `(n:L {k: v})`) and ramp `OrderedIndexScan` chunk size for exact `PROFILE` node-read counts.

### Removed
- Retire the legacy ADR-1083 §3 interpreter shortcuts (`exec/ordered_distinct.rs`, `exec/index_aggregates.rs`, ADR-1020 `nullable_prefix`/`RELATE_NULLABLE_FIRST_PAGE`, ADR-1019 `RELATE_INDEX_DISTINCT_COUNT`, `SMALL_IN_LIST_CROSSOVER`, and `single_id_extremum`).
