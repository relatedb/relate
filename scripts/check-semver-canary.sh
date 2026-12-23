#!/bin/sh
# The api-stability canary (ADR-0960): prove cargo-semver-checks fires.
#
# scripts/tests/fixtures/semver-canary/head removes a public function that
# .../base exports. The check must exit 100 (the tool's semver-violation
# status); zero means the gate is silently green, anything else a changed
# exit contract, and either fails the lane.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
fx="$root/scripts/tests/fixtures/semver-canary"
# The status must be exactly the tool's semver-violation code (100): the gate
# maps that one status to the waivable break, so a different non-zero status
# (the tool's error code, or a changed contract) must fail here, loudly.
# shellcheck source=lib/semver_status.sh
. "$root/scripts/lib/semver_status.sh"
rc=0
out=$(cargo semver-checks --manifest-path "$fx/head/Cargo.toml" --baseline-root "$fx/base" 2>&1) || rc=$?
if [ "$rc" -eq 0 ]; then
    echo "check-semver-canary: the seeded removal passed cargo-semver-checks: the gate is blind" >&2
    exit 1
fi
if [ "$rc" -ne "$SEMVER_TOOL_BREAK" ]; then
    echo "check-semver-canary: the seeded removal exited $rc, not $SEMVER_TOOL_BREAK: the tool's exit contract changed (scripts/lib/semver_status.sh), so the gate's label check would be unreachable" >&2
    echo "$out" >&2
    exit 1
fi
# The lint name proves the failure is the seeded removal, not a tool error.
case $out in
*function_missing*) ;;
*)
    echo "check-semver-canary: failed without reporting function_missing:" >&2
    echo "$out" >&2
    exit 1
    ;;
esac
cargo semver-checks --manifest-path "$fx/base/Cargo.toml" --baseline-root "$fx/base" >/dev/null
echo "check-semver-canary: seeded break caught, identical crate passes"
