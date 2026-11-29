### Changed

- `relate agent-feedback` is gated by the person's feedback grant alone: `DO_NOT_TRACK`,
  `RELATE_TELEMETRY` and the config `telemetry` key govern automatic usage metrics only
  and no longer suppress a granted report, the agent error hint, or the `relate feedback`
  state line. The install/upgrade grant ask stays quiet when telemetry is off.
- Every `agent-feedback` outcome carries a plain-language `message` (also printed to
  stderr) saying whether the report went out and what to do next, and only `sent` exits 0:
  a `skipped` outcome now exits 1. The `do_not_track` and `telemetry_off` reasons are gone.
