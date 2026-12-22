#!/bin/sh
# perf_det_measure.sh timeboxes every step with GNU `timeout`, the repository's
# one policy (verify-local.sh has the same guard). Without it on PATH (macOS
# without coreutils) it must stop at once with exit 2 and the install hint,
# not fall back or die later with a bare 127. A stub `timeout` on PATH passes
# the guard, which proves the guard is not unconditional (host-independent).
#
# Output and exit contract: scripts/tests/lib/tap.sh.

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

. "$ROOT/scripts/tests/lib/tap.sh"

tap_sandbox perf-det-measure-guard
mkdir "$sandbox/bin"
bash=$(command -v bash)

# PATH holds only an empty directory: `timeout` cannot be found, and the
# guard runs before anything else needs a tool.
tap_run_capture "$sandbox/none.out" "$sandbox/none.err" -- \
	env PATH="$sandbox/bin" "$bash" "$ROOT/scripts/perf_det_measure.sh" "$sandbox" "$sandbox/out.json"
[ "$tap_status" -eq 2 ]
tap_check "no timeout on PATH: exit 2 (got $tap_status)" $?
assert_present "no timeout on PATH: the message names the fix" "brew install coreutils" "$sandbox/none.err"

# A stub `timeout` on PATH (the host needs none): the guard must not fire.
printf '#!/bin/sh\nexit 0\n' >"$sandbox/bin/timeout"
chmod +x "$sandbox/bin/timeout"
tap_run_capture "$sandbox/with.out" "$sandbox/with.err" -- \
	env PATH="$sandbox/bin:/usr/bin:/bin" "$bash" "$ROOT/scripts/perf_det_measure.sh" "$sandbox" "$sandbox/out.json"
assert_absent "a timeout on PATH: the guard does not fire" "brew install coreutils" "$sandbox/with.err"

tap_done
