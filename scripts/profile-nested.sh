#!/usr/bin/env bash
# Build every ref with line-table debuginfo + frame pointers, then profile the
# nested-body queries on each binary with callgrind (deterministic
# instruction counts) and perf (counters + sampled time) on ONE machine
# (REL8-3023 root-cause breakdown), and time them with the A/B driver.
#
#   scripts/profile-nested.sh <refs-file> <out-dir> [timing-reps]
#
# Same ref-file format as scripts/ab-nested-latency.sh. A ref that fails to
# build is logged and skipped. Reporting only: nothing here gates.
set -euo pipefail

refs_file=${1:?usage: profile-nested.sh <refs-file> <out-dir> [timing-reps]}
out=${2:?usage: profile-nested.sh <refs-file> <out-dir> [timing-reps]}
reps=${3:-9}

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$out/bins" "$out/stage"
cp "$here/profile-nested.py" "$here/ab-nested-latency.py" "$out/stage/"
cp "$refs_file" "$out/stage/refs.txt"

# Line tables for symbolication, frame pointers for perf -g; the same flags
# on every ref, so codegen differences cancel. Keep whatever linker flags the
# CI preamble exported (mold) and append ours.
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
export CARGO_PROFILE_RELEASE_STRIP=none
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-} -C force-frame-pointers=yes"
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS || true

orig=$(git rev-parse --abbrev-ref HEAD)
[ "$orig" = HEAD ] && orig=$(git rev-parse HEAD)
trap 'git checkout -q "$orig" 2>/dev/null || true' EXIT

: >"$out/order.tsv"
while IFS= read -r ref; do
  ref=${ref%%#*}
  ref=$(echo "$ref" | xargs)
  [ -z "$ref" ] && continue
  if ! sha=$(git rev-parse --verify --quiet "$ref^{commit}"); then
    echo "profile-nested: $ref does not resolve, skipped" >&2
    continue
  fi
  label=$(git rev-parse --short=9 "$sha")
  subject=$(git log -1 --format=%s "$sha" | cut -c1-90)
  echo "profile-nested: building $ref ($label) $subject" >&2
  git checkout -q --detach "$sha"
  if cargo build --release -p relate-cli --bin relate >"$out/build-$label.log" 2>&1; then
    cp target/release/relate "$out/bins/$label"
    printf '%s\t%s\t%s\n' "$label" "$ref" "$subject" >>"$out/order.tsv"
  else
    echo "profile-nested: build of $ref ($label) FAILED, skipped" >&2
  fi
done <"$out/stage/refs.txt"
git checkout -q "$orig"

# Environment facts the report needs (allocator, CPU, tool versions).
{
  echo "## uname"; uname -a
  echo "## cpu"; lscpu | head -20
  echo "## libc"; ldd --version | head -1
  echo "## valgrind"; valgrind --version 2>&1 || true
  echo "## perf"; perf --version 2>&1 || true
  echo "## paranoid"; cat /proc/sys/kernel/perf_event_paranoid 2>&1 || true
} >"$out/env.txt" 2>&1

python3 -I "$out/stage/profile-nested.py" "$out" || echo "profile-nested: profiling driver failed" >&2
python3 -I "$out/stage/ab-nested-latency.py" "$out" "$reps" || echo "profile-nested: timing driver failed" >&2
