#!/usr/bin/env bash
# Run a Linux x86-64 binary on the x86-64 baseline CPU model.
#
# The release binary must run on every x86-64 CPU, so no instruction above
# the baseline may execute. Two regressions the ELF note check
# (scripts/check-linux-isa.sh) cannot see are caught only by executing:
# a target_feature-gated kernel whose runtime guard was dropped, and a build
# that raised the whole target CPU (an env RUSTFLAGS target-cpu=x86-64-v2/3/4
# replaces .cargo/config.toml's baseline pin, and rustc emits no "x86 ISA
# needed" note at any target-cpu, so the note is silent either way).
#
# This gate executes under qemu-user's `qemu64` model with every feature
# above the x86-64 baseline named off, so any such instruction executed traps
# as SIGILL (exit 132). A guarded kernel still passes: the runtime probe sees
# the model's capability, declines the wider tier, and the baseline path runs.
#
# The model's name is not trusted. `--self-check` compiles
# scripts/isa-baseline-canary.rs and requires it to trap, so a QEMU version
# whose `qemu64` gained a feature cannot silently blind the gate; every lane
# runs `--self-check` before the binary it gates.
#
# Usage: check-x86-baseline-exec.sh --self-check
#        check-x86-baseline-exec.sh BINARY [ARGS...]
set -euo pipefail

# The baseline model: qemu's generic x86-64 CPU with the v2/v3 feature deltas
# named off explicitly, because a model's contents vary by QEMU version and a
# model that advertised one of these would let an above-baseline instruction
# run. `--self-check` proves popcnt is actually gone.
cpu='qemu64,-popcnt,-sse4.1,-sse4.2,-avx,-avx2'

# The self-check's positive leg: the baseline model with POPCNT, so the
# canary's instruction is legal there.
probe_cpu='qemu64,+popcnt'

# A guest killed by a signal surfaces as 128+N, so SIGILL (4) is 132.
sigill=132

# Name a missing tool with what installs it; every gate dependency uses this.
require_tool() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "check-x86-baseline-exec: $1 not found ($2)" >&2
    exit 2
  fi
}

require_tool qemu-x86_64 "install qemu-user"

# Prove the model and the userland before any lane trusts the gate's verdict.
# The canary must RUN under `probe_cpu` (POPCNT available) and SIGILL under
# the baseline model: a model that never traps is blind, and a guest userland
# that traps at startup regardless of the model is a broken environment, not
# a detection.
run_self_check() {
  local here status canary_out
  if [[ $# -ne 0 ]]; then
    echo "usage: $0 --self-check" >&2
    exit 2
  fi
  require_tool rustc "the self-check compiles the canary"
  here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  # Global on purpose: bash restores the function's locals before an EXIT
  # trap runs, so a local here would reach `rm -rf` as an empty name.
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  # The target is explicit: the canary must be an x86-64 ELF whatever the
  # host is, so a wrong build fails at compile time instead of feeding
  # qemu-x86_64 another architecture.
  rustc --edition 2021 -O --target x86_64-unknown-linux-gnu \
    "$here/isa-baseline-canary.rs" -o "$tmp/canary"
  # Positive leg: the canary's only contract is to execute POPCNT, which is
  # legal under the probe model. A trap here means the guest userland (ld.so,
  # libc) executes above the baseline at startup or QEMU could not run the
  # canary — the gate would then pass for the wrong reason.
  status=0
  canary_out=$(qemu-x86_64 -cpu "$probe_cpu" "$tmp/canary" 2>&1) || status=$?
  if [[ $status -ne 0 ]]; then
    printf '%s\n' "$canary_out" >&2
    echo "check-x86-baseline-exec: the canary did not run under $probe_cpu (exit $status, expected 0): the guest userland traps at startup or QEMU could not run the canary" >&2
    exit 1
  fi
  # Negative leg: under the baseline model the same POPCNT must SIGILL (128+4).
  status=0
  canary_out=$(qemu-x86_64 -cpu "$cpu" "$tmp/canary" 2>&1) || status=$?
  if [[ $status -ne "$sigill" ]]; then
    printf '%s\n' "$canary_out" >&2
    echo "check-x86-baseline-exec: the baseline CPU model ($cpu) did not trap POPCNT (canary exit $status, expected $sigill): the gate is blind" >&2
    exit 1
  fi
  echo "check-x86-baseline-exec: canary runs under $probe_cpu and traps POPCNT under $cpu"
}

case "${1-}" in
  --self-check)
    shift
    run_self_check "$@"
    exit
    ;;
  --*)
    echo "check-x86-baseline-exec: unknown flag: $1" >&2
    exit 2
    ;;
esac

if [[ $# -lt 1 ]]; then
  echo "usage: $0 [--self-check] BINARY [ARGS...]" >&2
  exit 2
fi
binary=$1
shift

if [[ ! -f "$binary" ]]; then
  echo "check-x86-baseline-exec: $binary: no such file" >&2
  exit 2
fi
require_tool readelf "install binutils"

# Refuse a binary the model does not describe. qemu would reject it anyway,
# but the error must name this gate's contract instead of qemu's.
if ! header=$(LC_ALL=C readelf -h "$binary" 2>/dev/null); then
  echo "check-x86-baseline-exec: $binary: readelf failed (not an ELF file?)" >&2
  exit 1
fi
machine=$(printf '%s\n' "$header" | sed -n 's/^ *Machine: *//p')
if [[ "$machine" != *X86-64* ]]; then
  echo "check-x86-baseline-exec: $binary: not an x86-64 ELF (Machine: ${machine:-none})" >&2
  exit 2
fi

# The `|| status=$?` keeps `set -e` from exiting before the cause is named.
status=0
qemu-x86_64 -cpu "$cpu" "$binary" "$@" || status=$?
if [[ $status -eq "$sigill" ]]; then
  echo "check-x86-baseline-exec: $binary: illegal instruction under CPU model '$cpu'" >&2
  echo "check-x86-baseline-exec: an instruction above the x86-64 baseline executed — an ungated target_feature kernel, or a build raised beyond the baseline target-cpu" >&2
fi
exit "$status"
