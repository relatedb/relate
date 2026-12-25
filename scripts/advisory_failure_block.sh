#!/usr/bin/env bash
# The remediation block a failing advisory scanner step ends with: which
# scanner, why the rule exists, how to fix, when to escalate. One entry per
# scanner of .github/workflows/dependency-advisories.yml (ADR-1041); the
# block shape is scripts/remediation.sh's.
#
# Usage: advisory_failure_block.sh rust|osv|pip-audit|trivy|gate
set -euo pipefail
# shellcheck source=scripts/remediation.sh
. "$(dirname "$0")/remediation.sh"

why="ADR-1041: a dependency with a published advisory ships, or builds the release with, known-vulnerable code; this nightly scan is how an advisory published after the last change is seen."
escalate="no fixed version exists and the dependency ships in a release artifact, or an expired ignore needs extending: ask the human driver; never extend an ignore to turn the run green."
case "${1:-}" in
  rust)      tool="cargo deny (advisories)"; fix="bump the named crate in Cargo.lock to a fixed release" ; ignore="deny.toml" ;;
  osv)       tool="osv-scanner"; fix="bump the named package (npm, NuGet, Go, Maven or a Python extra) to a fixed version"; ignore="osv-scanner.toml" ;;
  pip-audit) tool="pip-audit"; fix="raise the extra's lower bound past the vulnerable version"; ignore="" ;;
  trivy)     tool="trivy (product container image)"; fix="fix the image: bump the base image pin in the root Dockerfile to a republished digest that carries the fixed package, or keep the apk upgrade in the stage until one exists"; ignore="" ;;
  gate)      tool="cargo deny introduced-by-this-change gate self-test"; fix="read the failing assertion above: a seeded scan that goes green, errors or never runs means the per-pull-request advisory gate (scripts/advisories_new.py) is broken or vacuous; fix the gate, not the seed"; ignore=""; escalate="the seeded scan cannot be made to run, or fails on main with no change to the gate: tell the human driver; never skip the self-test or loosen the seed to turn the run green."; why="ADR-0989 and ADR-1041: the per-pull-request advisory gate is only a gate if its scan path really runs; this nightly self-test forces that path on a synthetic lock change so a broken or skipped scan is seen the same day, not when some pull request happens to change Cargo.lock." ;;
  *) echo "usage: $0 rust|osv|pip-audit|trivy|gate" >&2; exit 2 ;;
esac
if [ -n "$ignore" ]; then
  fix="$fix. Only when no fixed version exists or the code path is unreachable, add an ignore in $ignore with a reason and an expiry date, in its own reviewed pull request"
else
  fix="$fix (this scanner has no ignore file, so there is nothing to ignore)"
fi

remediation "$tool" \
  "$why" \
  "$fix." \
  "$escalate"
