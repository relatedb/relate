#!/usr/bin/env bash
# The Vortex store-on versus store-off A/B harness (ADR-0734 point 8): build
# the release CLI once, generate a parquet-wide checkpoint of N nodes with one
# promoted key (cached under TMPDIR), then open it three times per arm and
# print one JSON line of medians — peak RSS and open time from time(1), the
# whole-node and promoted-key point-read p50 from --timings, and the ADR-0245
# band verdict per measurement.
#
# usage: scripts/vortex-ab.sh [--nodes N] [--key-kind int|float|string]
#
# time(1) (GNU `-v` on CI Linux, BSD `-l` on macOS) and the load average
# (`sysctl -n vm.loadavg`, `/proc/loadavg`) are probed on observed output, so
# a host with neither fails here by name, not as a misreported open failure.
# Reporting only — the sqlite-gate rule: no reading fails the script, only a
# run it cannot read back (a failed open, a time(1) output whose fields never
# matched).
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TIME_BIN=${VORTEX_AB_TIME:-/usr/bin/time}
PROC_LOADAVG=${VORTEX_AB_PROC_LOADAVG:-/proc/loadavg}
RUNS=3
NODES=2000000
KEY_KIND=int
KEY=key

die() { printf 'vortex-ab: %s\n' "$*" >&2; exit 2; }

usage() {
	cat <<'EOF'
usage: scripts/vortex-ab.sh [--nodes N] [--key-kind int|float|string]

Build the release relate CLI with the vortex-store and parquet features,
generate (or reuse) a parquet-wide checkpoint of N :Item nodes carrying one
promoted key, open it three times with the Vortex property store off and
three times with it on, and print one JSON line of medians: peak RSS, open
time, and the whole-node and promoted-key point-read p50 of each arm, with
the ADR-0245 band verdict per measurement.

  --nodes N        node count of the checkpoint (default 2000000)
  --key-kind KIND  the promoted key's value kind: int, float or string
                   (default int)
  -h, --help       print this help

env:
  TMPDIR                  the checkpoint cache lives at
                          $TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>
  CARGO_TARGET_DIR        cargo's build output; the CLI is read from
                          <CARGO_TARGET_DIR>/release/relate
  VORTEX_AB_TIME          time(1) to wrap each run (default /usr/bin/time;
                          GNU -v on CI Linux, BSD -l on macOS)
  VORTEX_AB_PROC_LOADAVG  the load-average file the sysctl probe falls back
                          to (default /proc/loadavg)
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--nodes)
			[ $# -ge 2 ] || die "--nodes requires a value"
			NODES=$2
			shift 2
			;;
		--key-kind)
			[ $# -ge 2 ] || die "--key-kind requires a value"
			KEY_KIND=$2
			shift 2
			;;
		-h | --help)
			usage
			exit 0
			;;
		*) die "unknown argument '$1' (see --help)" ;;
	esac
done

case "$NODES" in
	'' | *[!0-9]*) die "node count must be a positive integer (got '$NODES')" ;;
esac
[ "$NODES" -gt 0 ] || die "node count must be a positive integer (got '$NODES')"

case "$KEY_KIND" in
	int) VALUE='i' ;;
	float) VALUE='toFloat(i)' ;;
	string) VALUE='toString(i)' ;;
	*) die "--key-kind must be int, float or string (got '$KEY_KIND')" ;;
esac

# The time(1) format probes on observed output, like scripts/load-perf.sh:
# both candidate flags run against `true`, everything they emit lands in one
# file, one grep reads the label — so a host's three states (GNU, BSD,
# neither) are decided on output and the third fails by name here, not at
# run 1 as a misreported open failure. GNU prints peak RSS in kbytes, BSD in
# bytes.
probe=$(mktemp "${TMPDIR:-/tmp}/vortex-ab-probe.XXXXXX") || die "cannot create a probe file"
trap 'rm -f "$probe"' EXIT
if "$TIME_BIN" -v -o "$probe" true >/dev/null 2>&1 && grep -q 'Maximum resident set size' "$probe"; then
	TIME_FMT=gnu
elif "$TIME_BIN" -l true >"$probe" 2>&1 && grep -q 'maximum resident set size' "$probe"; then
	TIME_FMT=bsd
else
	rm -f "$probe"
	trap - EXIT
	die "$TIME_BIN is neither GNU (-v) nor BSD (-l) time(1): no peak-RSS line"
fi
rm -f "$probe"
trap - EXIT

# The load source, probed once on observed output like time(1): macOS prints
# `{ 1.00 5.00 15.00 }`, Linux's /proc/loadavg `1.00 5.00 15.00 1/123 456`.
# A host with neither fails by name before the build and the generation.
if raw=$(sysctl -n vm.loadavg 2>/dev/null) \
	&& printf '%s\n' "$raw" | grep -Eq '^\{ [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? \}$'; then
	LOAD_SOURCE=sysctl
elif [ -r "$PROC_LOADAVG" ] \
	&& grep -Eq '^[0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)?( |$)' "$PROC_LOADAVG"; then
	LOAD_SOURCE=proc
else
	die "neither 'sysctl -n vm.loadavg' nor $PROC_LOADAVG printed a load average"
fi

# One stamp shape for both sources: `1min 5min 15min` on stdout.
load_stamp() {
	case "$LOAD_SOURCE" in
		sysctl) sysctl -n vm.loadavg | awk '{ print $2, $3, $4 }' ;;
		proc) cut -d' ' -f1-3 "$PROC_LOADAVG" ;;
	esac
}

TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
case "$TARGET_DIR" in
	/*) ;;
	*) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN=$TARGET_DIR/release/relate

printf 'vortex-ab: building the release CLI (vortex-store, parquet)\n' >&2
(
	cd "$ROOT"
	cargo build --release -p relate-cli --features vortex-store,parquet >&2
)
[ -x "$BIN" ] || die "no release CLI at $BIN"

CACHE_ROOT="${TMPDIR:-/tmp}/relate-vortex-ab"
CACHE=$CACHE_ROOT/checkpoint-$NODES-$KEY_KIND
STAMP="nodes=$NODES kind=$KEY_KIND key=$KEY"

# One node row per id, every row carrying the one promoted key: parquet-wide
# promotion (ADR-0534) derives the p_<key> column from exactly this shape.
STMT="UNWIND range(0, $((10#$NODES - 1))) AS i CREATE (:Item {$KEY: $VALUE})"

# The checkpoint's rows and parts are the promise the A/B rests on: a store
# over a truncated or non-parquet checkpoint would measure the wrong thing.
validate_checkpoint() { # $1 = the generated directory
	local manifest=$1/manifest.json
	[ -f "$manifest" ] || die "generation wrote no manifest at $manifest"
	python3 - "$manifest" "$NODES" <<'PY'
import json
import sys

manifest, nodes = sys.argv[1], int(sys.argv[2])
with open(manifest) as handle:
    store = json.load(handle)
parts = store.get("node_parts") or []
if not parts:
    sys.exit("vortex-ab: the checkpoint has no node parts")
rows = sum(part["rows"] for part in parts)
if rows != nodes:
    sys.exit(f"vortex-ab: the checkpoint has {rows} node rows, expected {nodes}")
if not all(str(part["path"]).endswith(".parquet") for part in parts):
    sys.exit("vortex-ab: a node part is not a parquet part")
PY
}

gen_tmp=
runs_dir=
cleanup() {
	[ -z "$gen_tmp" ] || rm -rf "$gen_tmp"
	[ -z "$runs_dir" ] || rm -rf "$runs_dir"
}
trap cleanup EXIT

need_generate=1
if [ -f "$CACHE/manifest.json" ] && [ "$(cat "$CACHE/stamp" 2>/dev/null)" = "$STAMP" ]; then
	need_generate=0
fi

if [ "$need_generate" -eq 1 ]; then
	mkdir -p "$CACHE_ROOT"
	gen_tmp="$CACHE_ROOT/.checkpoint-$NODES-$KEY_KIND.tmp.$$"
	rm -rf "$gen_tmp"
	printf 'vortex-ab: generating the %s-node %s-key checkpoint\n' "$NODES" "$KEY_KIND" >&2
	env -u RELATE_PREVIEW \
		"$BIN" query "$STMT" --database "$gen_tmp" --snapshot-format parquet >/dev/null
	validate_checkpoint "$gen_tmp"
	printf '%s\n' "$STAMP" >"$gen_tmp/stamp"
	rm -rf "$CACHE"
	mv "$gen_tmp" "$CACHE"
	gen_tmp=
fi

# One fresh copy per run: an open never sees a sibling run's lock files, and
# the cached checkpoint stays pristine.
RUNS_DIR=$(mktemp -d "${TMPDIR:-/tmp}/vortex-ab-runs.XXXXXX")
runs_dir=$RUNS_DIR

# The two query-latency probes ADR-0734 point 9's gate names, each in its own
# process per arm and run so neither reads a decode cache the other filled:
# the whole-node read (`RETURN properties(n)`, the compact row with the
# promoted column merged in) and the promoted-key point read, both by id seek
# on the checkpoint's middle node.
MID=$((NODES / 2))
NODE_PROBE="MATCH (n) WHERE id(n) = $MID RETURN properties(n)"
POINT_PROBE="MATCH (n) WHERE id(n) = $MID RETURN n.$KEY"

rss_off=()
rss_on=()
open_off=()
open_on=()
node_off=()
node_on=()
point_off=()
point_on=()
loads_json=

gnu_field() { # $1 = label, $2 = output file; last match wins, no match prints nothing
	awk -v lbl="$1" 'index($0, lbl) { v = $NF } END { print v }' "$2"
}
bsd_field() { # $1 = label, $2 = output file; no match prints nothing
	awk -v lbl="$1" 'index($0, lbl) { v = $1 } END { print v }' "$2"
}
to_bytes() { # bytes out of GNU's kbytes; empty in, empty out
	awk -v k="$1" 'BEGIN { if (k == "") { print ""; exit } printf "%.0f", k * 1024 }'
}
rss_bytes() { # $1 = time(1) output file; GNU prints kbytes, BSD bytes
	case "$TIME_FMT" in
		gnu) to_bytes "$(gnu_field 'Maximum resident set size' "$1")" ;;
		bsd) bsd_field 'maximum resident set size' "$1" ;;
	esac
}

# h:mm:ss.cc / m:ss.cc / ss.cc -> seconds; empty in, empty out.
to_seconds() {
	awk -v t="$1" 'BEGIN {
		if (t == "") { print ""; exit }
		n = split(t, f, ":")
		s = 0
		for (i = 1; i <= n; i++) s = s * 60 + f[i]
		printf "%.3f", s
	}'
}
real_seconds() { # $1 = time(1) output file
	case "$TIME_FMT" in
		gnu) to_seconds "$(gnu_field 'Elapsed (wall clock)' "$1")" ;;
		# The BSD summary line is positional; select on its field shape
		# so a command's own stderr cannot counterfeit it.
		bsd) awk 'NF == 6 && $2 == "real" { v = $1 } END { print v }' "$1" ;;
	esac
}

# A probe's execute time from its own process: one statement, one `--timings`
# terminal line. Sets PROBE_MS.
probe_ms() { # $1 = checkpoint copy, $2 = off|on, $3 = run number, $4 = statement, $5 = probe name
	local out="$RUNS_DIR/$2-$3-$5.jsonl" flag=
	if [ "$2" = on ]; then flag=--vortex-store; fi
	if ! env -u RELATE_PREVIEW "$BIN" query "$4" --database "$1" --read-only \
		$flag --jsonl --timings >"$out" 2>&1; then
		sed -n '1,20p' "$out" >&2
		die "store-$2 run $3 probe failed"
	fi
	local values count
	values=$(python3 - "$out" <<'PY'
import json
import sys

values = []
with open(sys.argv[1]) as handle:
    for line in handle:
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        timings = obj.get("timings")
        if isinstance(timings, dict) and "execute_ms" in timings:
            values.append(f"{float(timings['execute_ms']):.6f}")
print(" ".join(values))
PY
	)
	count=$(wc -w <<<"$values")
	[ "$count" -eq 1 ] || die "store-$2 run $3 probe: $count timings lines, expected 1"
	PROBE_MS=$values
}

run_one() { # $1 = off|on, $2 = run number
	local mode=$1 run=$2 dir="$RUNS_DIR/$1-$2" out="$RUNS_DIR/$1-$2.time" flag=
	if [ "$mode" = on ]; then flag=--vortex-store; fi
	cp -R "$CACHE" "$dir"
	local l1 l5 l15
	read -r l1 l5 l15 <<<"$(load_stamp)"
	case "$TIME_FMT" in
		gnu)
			if ! env -u RELATE_PREVIEW "$TIME_BIN" -v -o "$out" \
				"$BIN" query 'RETURN 1' --database "$dir" --read-only $flag \
				>/dev/null 2>"$out.diag"; then
				sed -n '1,20p' "$out" "$out.diag" 2>/dev/null >&2 || true
				die "store-$mode run $run failed"
			fi
			;;
		bsd)
			# BSD time folds its stats into the command's stderr.
			if ! env -u RELATE_PREVIEW "$TIME_BIN" -l \
				"$BIN" query 'RETURN 1' --database "$dir" --read-only $flag \
				>/dev/null 2>"$out"; then
				sed -n '1,20p' "$out" 2>/dev/null >&2 || true
				die "store-$mode run $run failed"
			fi
			;;
	esac
	local rss real
	rss=$(rss_bytes "$out")
	real=$(real_seconds "$out")
	[ -n "$rss" ] || die "run $mode/$run: time(1) printed no peak RSS"
	[ -n "$real" ] || die "run $mode/$run: time(1) printed no real time"
	case "$mode" in
		off) rss_off+=("$rss"); open_off+=("$real") ;;
		on) rss_on+=("$rss"); open_on+=("$real") ;;
	esac
	probe_ms "$dir" "$mode" "$run" "$NODE_PROBE" whole-node
	local node_ms=$PROBE_MS
	probe_ms "$dir" "$mode" "$run" "$POINT_PROBE" point-read
	local point_ms=$PROBE_MS
	case "$mode" in
		off) node_off+=("$node_ms"); point_off+=("$point_ms") ;;
		on) node_on+=("$node_ms"); point_on+=("$point_ms") ;;
	esac
	loads_json="${loads_json:+$loads_json,}{\"mode\":\"$mode\",\"run\":$run,\"loadavg\":[$l1,$l5,$l15]}"
}

for n in $(seq 1 "$RUNS"); do
	run_one off "$n"
	run_one on "$n"
done

median() { printf '%s\n' "$@" | sort -n | sed -n '2p'; }
mb() { awk -v bytes="$1" 'BEGIN { printf "%.1f", bytes / 1048576 }'; }
secs() { printf '%.3f' "$1"; }
ms() { awk -v v="$1" 'BEGIN { printf "%.3f", v }'; }
pct() { # $1 = off, $2 = on
	awk -v off="$1" -v on="$2" 'BEGIN {
		if (off + 0 == 0) { printf "0.00"; exit }
		printf "%.2f", (on - off) * 100 / off
	}'
}

# ADR-0245's band verdict for the off-to-on step, the store-off arm as the
# reference: latency passes within max(1.5x off, off + 0.5 ms), memory within
# 1.15x off (the RSS ratio). Both arms run on one host in one invocation, so
# the 1.5 stays — the 3.0 widening compare-query-latency.py carries exists
# for a per-PR compare against a quiet-host freeze, which this A/B never does.
verdict_ms() { # $1 = off, $2 = on -> "band verdict"
	awk -v off="$1" -v on="$2" 'BEGIN {
		band = 1.5 * off
		floor = off + 0.5
		if (floor > band) band = floor
		band = sprintf("%.3f", band)
		on = sprintf("%.3f", on)
		printf "%s %s", band, (on + 0 > band + 0) ? "breach" : "pass"
	}'
}
verdict_mb() { # $1 = off, $2 = on -> "band verdict"
	awk -v off="$1" -v on="$2" 'BEGIN {
		band = sprintf("%.1f", 1.15 * off)
		printf "%s %s", band, (on + 0 > band + 0) ? "breach" : "pass"
	}'
}

rss_off_mb=$(mb "$(median "${rss_off[@]}")")
rss_on_mb=$(mb "$(median "${rss_on[@]}")")
open_off_s=$(secs "$(median "${open_off[@]}")")
open_on_s=$(secs "$(median "${open_on[@]}")")
node_off_ms=$(ms "$(median "${node_off[@]}")")
node_on_ms=$(ms "$(median "${node_on[@]}")")
point_off_ms=$(ms "$(median "${point_off[@]}")")
point_on_ms=$(ms "$(median "${point_on[@]}")")

read -r rss_band_mb rss_verdict <<<"$(verdict_mb "$rss_off_mb" "$rss_on_mb")"
read -r node_band_ms node_verdict <<<"$(verdict_ms "$node_off_ms" "$node_on_ms")"
read -r point_band_ms point_verdict <<<"$(verdict_ms "$point_off_ms" "$point_on_ms")"

printf '{"rss_off_mb":%s,"rss_on_mb":%s,"rss_delta_pct":%s,"open_off_s":%s,"open_on_s":%s,"open_delta_pct":%s,"rss_band_mb":%s,"rss_verdict":"%s","whole_node_p50_off_ms":%s,"whole_node_p50_on_ms":%s,"whole_node_band_ms":%s,"whole_node_verdict":"%s","point_read_p50_off_ms":%s,"point_read_p50_on_ms":%s,"point_read_band_ms":%s,"point_read_verdict":"%s","loads":[%s]}\n' \
	"$rss_off_mb" "$rss_on_mb" "$(pct "$rss_off_mb" "$rss_on_mb")" \
	"$open_off_s" "$open_on_s" "$(pct "$open_off_s" "$open_on_s")" \
	"$rss_band_mb" "$rss_verdict" \
	"$node_off_ms" "$node_on_ms" "$node_band_ms" "$node_verdict" \
	"$point_off_ms" "$point_on_ms" "$point_band_ms" "$point_verdict" \
	"$loads_json"
