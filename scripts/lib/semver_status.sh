#!/bin/sh
# The exit-status contract of cargo-semver-checks, in one place (ADR-0960).
# Measured on the pinned v0.52.0 (scripts/install-cargo-semver-checks.sh):
#   0    no breaking change
#   100  a semver violation (any number of crates, one is enough)
#   101  the tool failed: a bad baseline, an unknown package, a build error
# The gate's own statuses are 0 clean, 1 a break (a maintainer's approval
# label can waive it), 2 a tool failure (never waivable). The tool's own 1 is
# NOT a semver break: mapping it so is how the label check went unreachable.
# Source this file; `semver_gate_status RC` prints the gate status for RC.
SEMVER_TOOL_BREAK=100

semver_gate_status() {
  case "$1" in
    0) echo 0 ;;
    "$SEMVER_TOOL_BREAK") echo 1 ;;
    *) echo 2 ;;
  esac
}
