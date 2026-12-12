### Changed

- Cut per-statement fixed overhead on the plan-cache hit and front-end paths:
  lazy statement clock and canned CSV fixture initialization, widened
  inline-route admission for shallow cached plans with auto-parameters (with
  live stack-headroom guard), single-pass front-end preview-gate and
  statement validation, and fewer heap allocations during lexing and
  normalization.
