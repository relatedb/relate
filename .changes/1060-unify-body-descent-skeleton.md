### Notes

- Consolidation (ADR-0740): the nested-body projects-rows descent — the
  IR's `Query::projects_columns` and the executor's row-production
  ladder, previously two lockstep recursions kept in coordinated twin
  docs — is now one shared body-descent skeleton in the IR into which
  each layer injects only its concluding-clause verdict (the naming
  layer's `RETURN`-only base; the executor's planner-table base with its
  any-branch breadth and batched-call ruling). The executor's second
  recursion is deleted, the twins' divergent fabricated defaults over
  degenerate shapes become surfaced structural invariants, the naming
  verdict's match is exhaustive so a new IR clause variant is a compile
  error in both verdicts' homes, and a regression test pins the two
  verdicts' agreement over the nested-body vocabulary. Internal only —
  no dialect, output, or API change.
