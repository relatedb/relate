### Notes

- Added the `nested-bodies` corpus lane to `relate-query-latency` (five call
  shapes over the LDBC SF0.1 store: inline expression, expression-bodied
  local function, `CALL` subquery, query-bodied local function, local
  procedure) and a hermetic ratio guard, `nested_body_shapes`, that keeps the
  shapes within bands of each other. Test infrastructure only.
