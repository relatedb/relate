### Changed

- Reduced per-statement fixed overhead on the plan-cache hit and read-admission
  paths by caching a shared `Arc<SchemaSnapshot>` on `Graph` (invalidated on
  catalog, theater, or database mutations) and precomputing call-free
  plan-intrinsic gate facts on cached plans.
