#!/usr/bin/env bash
# The public Rust API gate (ADR-0960): cargo-semver-checks over every
# published workspace crate that already exists at the base ref.
#
# Usage: scripts/check-api-stability.sh [BASE_REF [--all]]   (default origin/main)
#   --all   compare every published crate, not only the affected ones (the
#           cache-warming run on main, and a deliberate full check)
#
# The baseline is the MERGE BASE of BASE_REF and HEAD, not BASE_REF's tip: a
# head that is behind main would otherwise report everything main added since
# the fork as removed. Only the crates the change can affect are compared
# (api_gate.py packages --changed); the rest cannot differ from the baseline.
#
# Runs against the current directory's repository, so CI can run a trusted
# copy of this script over the PR's checkout.
#
# Exit 0 clean, 1 on a semver-breaking change (cargo-semver-checks' own
# status), 2 when no comparison could be set up. The workflow decides whether
# a maintainer's approval label turns a failure into a pass; this script
# only measures.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
base="${1:-origin/main}"
# A failing enumeration must stop the gate: command substitution inside a
# `for` word list does not trip `set -e`, so capture it on its own line.
# A failure to reach a comparison is exit 2, not the waivable exit 1 that a
# real break gets.
merge_base=$(git merge-base "$base" HEAD) || exit 2
scope=--changed
[ "${2:-}" = "--all" ] && scope=
# shellcheck disable=SC2086 # $scope is one flag or nothing
packages=$(python3 "$here/api_gate.py" packages --base "$merge_base" $scope) || exit 2
args=()
for p in $packages; do
  args+=(-p "$p")
done
if [ "${#args[@]}" -eq 0 ]; then
  echo "check-api-stability: no published crate affected since $merge_base; nothing to compare" >&2
  exit 0
fi
exec cargo semver-checks check-release --baseline-rev "$merge_base" "${args[@]}"
