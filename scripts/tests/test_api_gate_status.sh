#!/bin/sh
# The public-API gate's status contract (ADR-0960): cargo-semver-checks exits
# 100 for a break and 101 for a tool error, never 1. Locks the mapping, the
# script end to end over a stub `semver-checks`, the tool-failure step's
# message, and the workflow wiring that makes a break reach the label check.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
fail=0
check() { # NAME EXPECTED ACTUAL
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'" >&2; fail=1; fi
}
contains() { # NAME HAYSTACK NEEDLE
  case $2 in *"$3"*) echo "ok   $1" ;; *) echo "FAIL $1: missing '$3' in: $2" >&2; fail=1 ;; esac
}

. "$root/scripts/lib/semver_status.sh"
for pair in 0:0 100:1 1:2 2:2 101:2 137:2; do
  check "status ${pair%%:*} maps to gate ${pair##*:}" "${pair##*:}" "$(semver_gate_status "${pair%%:*}")"
done

# End to end: a stub cargo answers `semver-checks` with $STUB_RC and defers
# everything else (cargo metadata) to the real cargo.
stub=$(mktemp -d)
trap 'rm -rf "$stub"' EXIT
real_cargo=$(command -v cargo)
cat >"$stub/cargo" <<S
#!/bin/sh
if [ "\${1:-}" = semver-checks ]; then exit "\${STUB_RC:?}"; fi
exec "$real_cargo" "\$@"
S
chmod +x "$stub/cargo"
run_gate() { # STUB_RC -> prints "<exit>|<stderr>"
  rc=0
  err=$(STUB_RC=$1 PATH="$stub:$PATH" bash scripts/check-api-stability.sh HEAD --all 2>&1 >/dev/null) || rc=$?
  printf '%s|%s' "$rc" "$err"
}
out=$(run_gate 0);   check "tool 0 is a clean gate" 0 "${out%%|*}"
out=$(run_gate 100); check "tool 100 is the waivable break (gate 1)" 1 "${out%%|*}"
contains "a break prints the remediation block" "$out" "Escalate when:"
out=$(run_gate 101); check "tool 101 is a tool failure (gate 2)" 2 "${out%%|*}"
contains "a tool failure names the tool status" "$out" "cargo-semver-checks exited 101"
out=$(run_gate 1);   check "tool 1 is NOT a break (gate 2)" 2 "${out%%|*}"

# The tool-failure step: the status, the rule, the fix, the escalation.
rc=0
msg=$(RC=101 bash scripts/api-gate-tool-failure.sh "Public Rust API" 2>&1) || rc=$?
check "the tool-failure step fails" 1 "$rc"
for needle in "status 101" "Why it is a rule:" "How to fix:" "Escalate when:"; do
  contains "the tool-failure step prints '$needle'" "$msg" "$needle"
done

# Workflow wiring: both steps run the message script with the step's status,
# and a break (rc == '1') is what the label step waits for.
python3 - <<'P'
import re, sys
t = open("scripts/../.github/workflows/ci.yml").read()
steps = re.findall(r"- name: A tool failure is not waivable\n(.*?)(?=\n      - |\n  [a-z]|\Z)", t, re.S)
ok = len(steps) == 2 and all("api-gate-tool-failure.sh" in s and "RC: ${{ steps." in s for s in steps)
print(("ok   " if ok else "FAIL ") + "both tool-failure steps print the status through api-gate-tool-failure.sh")
sys.exit(0 if ok else 1)
P
[ $? -eq 0 ] || fail=1
exit "$fail"
