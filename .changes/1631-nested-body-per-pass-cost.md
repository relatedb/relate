### Notes

- A nested body (`CALL {}`, `COLLECT {}`, a query-bodied local function or
  procedure) no longer allocates a fresh empty scope or derives an unused
  `ORDER BY` parking prefix on every pass; roughly 3–4% off the per-call cost
  on the nested-body latency A/B. Most of the remaining per-pass overhead sits
  in the clause loop and projection classification.
