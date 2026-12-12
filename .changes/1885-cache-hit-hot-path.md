### Changed

- Cut per-statement cache-hit overhead by fast-pathing `SinkProjection::new`
  when `ORDER BY` is empty, precomputing `plan_may_need_hit_veto` and
  `PostExplainFacts` on cached plan handles, skipping `token_changes` and
  `GraphPatternStats` in `admit_from_cache` when no commits occurred, and
  initializing `CancelSlot` lazily with an idle `CancelToken` reuse path.
