### Fixed

- A usage error no longer suggests the rejected flag back as its own
  correction: `relate skill list --force` printed `Did you mean
  '--force'?` — the flag belongs to `skill install` and `skill remove`,
  so the exact rejected spelling is now silent, while near-miss
  corrections (`--forc` → `--force`) are unchanged.
