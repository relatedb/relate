### Notes

- Verification: a manually dispatched, research-only overfit audit lane
  (`.github/workflows/overfit-audit.yml`, `docs/verification/overfit-audit.md`):
  a deterministic pre-pass per shard of the executor, planner, front and
  storage crates, a bounded model step in the review lanes' sandbox, a
  deterministic check of every model claim, and one issue per run. Never a
  merge gate or a required status; no change to the engine or any surface.
