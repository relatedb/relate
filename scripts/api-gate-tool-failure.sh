#!/usr/bin/env bash
# The public-API gate's "a tool failure is not waivable" step (ADR-0960):
# print what failed, with the status, then the rule, the fix and the
# escalation, and exit 1. Never waivable by a label.
# Usage: api-gate-tool-failure.sh GATE_NAME   (the tool's status in $RC)
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=remediation.sh
. "$here/remediation.sh"
echo "$1: the tool exited with status ${RC:-unset}, which is neither clean (0) nor a break (1); this is a tool failure, not a waivable break." >&2
remediation "$1" \
  "ADR-0960: a break of the public API can be waived by a maintainer's label; a tool that failed to run decides nothing, so it is never waivable." \
  "read the step above this one: a bad baseline ref, a build error or an unknown package is fixed by re-running after the cause is removed; a status the gate does not know means the tool's exit contract changed (scripts/lib/semver_status.sh)." \
  "the same status repeats on a clean re-run: the pinned tool or the gate script is wrong, so ask the human driver; do not add the label."
exit 1
