#!/usr/bin/env bash
# Same-VM A/B of the nested-body latency across git refs (REL8-3023).
#
#   scripts/ab-nested-latency.sh <refs-file> <out-dir> [reps]
#
# <refs-file>: one git ref per line (tag, branch or sha); blank lines and
# `#` comments are skipped. Each ref is checked out in THIS work tree in
# turn (detached) and `cargo build --release -p relate-cli --bin relate`
# runs on it, so cargo reuses everything the refs share; the binary is
# copied to <out-dir>/bins/<label>. A ref that fails to build is logged and
# left out of the report, never fatal. Then scripts/ab-nested-latency.py
# times the same queries on every binary, interleaved in one process, on
# this one machine: a drift between refs is a difference between rows of
# one report, never between two runners.
#
# Run it from a clean checkout (it moves HEAD, and restores it at the end).
# It copies itself and the python half to <out-dir>/stage first: the
# checkouts rewrite scripts/ underneath it.
#
# Env: RELATE_AB_THREADS="1 0" — the RELATE_QUERY_THREADS settings the
# report measures (1 = sequential, 0 = every core); default "1 0".
set -euo pipefail

refs_file=${1:?usage: ab-nested-latency.sh <refs-file> <out-dir> [reps]}
out=${2:?usage: ab-nested-latency.sh <refs-file> <out-dir> [reps]}
reps=${3:-15}

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$out/bins" "$out/stage"
cp "$here/ab-nested-latency.py" "$out/stage/ab-nested-latency.py"
cp "$refs_file" "$out/stage/refs.txt"

orig=$(git rev-parse --abbrev-ref HEAD)
[ "$orig" = HEAD ] && orig=$(git rev-parse HEAD)
trap 'git checkout -q "$orig" 2>/dev/null || true' EXIT

: >"$out/order.tsv"
while IFS= read -r ref; do
  ref=${ref%%#*}
  ref=$(echo "$ref" | xargs)
  [ -z "$ref" ] && continue
  if ! sha=$(git rev-parse --verify --quiet "$ref^{commit}"); then
    echo "ab-nested-latency: $ref does not resolve, skipped" >&2
    continue
  fi
  label=$(git rev-parse --short=9 "$sha")
  subject=$(git log -1 --format=%s "$sha" | cut -c1-90)
  echo "ab-nested-latency: building $ref ($label) $subject" >&2
  git checkout -q --detach "$sha"
  if cargo build --release -p relate-cli --bin relate >"$out/build-$label.log" 2>&1; then
    cp target/release/relate "$out/bins/$label"
    printf '%s\t%s\t%s\n' "$label" "$ref" "$subject" >>"$out/order.tsv"
  else
    echo "ab-nested-latency: build of $ref ($label) FAILED, skipped (see build-$label.log)" >&2
  fi
done <"$out/stage/refs.txt"

git checkout -q "$orig"
python3 -I "$out/stage/ab-nested-latency.py" "$out" "$reps"
