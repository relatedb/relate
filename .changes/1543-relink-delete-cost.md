### Fixed

- Relationship delete/recreate loops ("move a pointer relationship")
  keep a stable per-delete cost: the sealed tier's tombstones are
  id-keyed instead of linearly scanned per delete, and a commit reclaims
  the adjacency hops of deletes no pinned snapshot can still see instead
  of leaving them for the next checkpoint (ADR-0850). A 2,000-cycle
  relink loop that grew 0.07 → 0.36 s across consecutive runs now runs
  every run at the first run's cost.
