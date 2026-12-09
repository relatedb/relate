#!/bin/sh
# The vortex-ab A/B harness's parse-and-report suite. The engine, time(1),
# sysctl and cargo are stubs — what is under test is everything else: the GNU
# and BSD time(1) extractions (GNU's h:mm:ss wall and kbytes RSS, BSD's
# value-first real line and byte RSS), both load sources (sysctl and
# /proc/loadavg), the --timings p50 pickup for the two point probes, the
# ADR-0245 band verdicts, and the refusal rules (a time(1) that is neither
# format, a host with no load source, a run whose peak-RSS line never
# matched, a probe pass without its timings line). A real 2M-node run belongs
# to the dispatch lane, not a test: its numbers are host properties.
#
# Assertions use the shared TAP harness (scripts/tests/lib/tap.sh).

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
SCRIPT=$ROOT/scripts/vortex-ab.sh

. "$ROOT/scripts/tests/lib/tap.sh"

tap_sandbox vortex-ab-test

mkdir -p "$sandbox/bin" "$sandbox/sysctl-ok" "$sandbox/sysctl-broken" \
	"$sandbox/target/release" "$sandbox/target-one/release" "$sandbox/tmp"

cat >"$sandbox/bin/cargo" <<'STUB'
#!/bin/sh
exit 0
STUB

# The engine stub: generates a manifest whose row count comes from the
# checkpoint statement, answers the open probe, and prints the two timings
# lines the script reads back (the same values on every run per arm, so each
# median is the value itself).
cat >"$sandbox/target/release/relate" <<'STUB'
#!/bin/sh
mode=off
timing=
for arg in "$@"; do
	[ "$arg" = "--vortex-store" ] && mode=on
	[ "$arg" = "--timings" ] && timing=1
done
case "$1" in
--version)
	echo "Relate v9.9.9-stub"
	exit 0
	;;
query)
	case "$2" in
	'RETURN 1') exit 0 ;;
	esac
	if [ "${3-}" = "--database" ] && [ "${5-}" = "--snapshot-format" ]; then
		rows=$(printf '%s' "$2" | sed -n 's/.*range(0, \([0-9]*\)).*/\1/p')
		mkdir -p "$4/nodes"
		printf '{"node_parts":[{"path":"nodes/p.parquet","rows":%d}]}' \
			"$((rows + 1))" >"$4/manifest.json"
		exit 0
	fi
	if [ -n "$timing" ]; then
		case "$2" in
		*"RETURN properties(n)"*)
			if [ "$mode" = on ]; then value=0.639123; else value=0.012345; fi
			;;
		*)
			if [ "$mode" = on ]; then value=0.122345; else value=0.011234; fi
			;;
		esac
		printf '{"n":1}\n{"timings":{"execute_ms":%s},"planCache":"miss"}\n' "$value"
		exit 0
	fi
	;;
esac
echo "stub: unhandled $*" >&2
exit 2
STUB

# The mute-probe stub passes generation and the open, but its probe pass
# prints no timings line — an unreadable pass the script must refuse.
cp "$sandbox/target/release/relate" "$sandbox/target-one/release/relate"
python3 - "$sandbox/target-one/release/relate" <<'PY'
import sys

path = sys.argv[1]
body = open(path).read()
needle = "\t\tprintf '{\"n\":1}\\n{\"timings\":{\"execute_ms\":%s},\"planCache\":\"miss\"}\\n' \"$value\"\n"
assert body.count(needle) == 1, f"stub needle found {body.count(needle)} times"
open(path, "w").write(body.replace(needle, ""))
PY

cat >"$sandbox/bin/time-gnu" <<'STUB'
#!/bin/sh
[ "$1" = "-v" ] && [ "$2" = "-o" ] || exit 64
out=$3
shift 3
"$@" || exit $?
cat >"$out" <<'EOF'
	Elapsed (wall clock) time (h:mm:ss or m:ss): 1:07.03
	Maximum resident set size (kbytes): 335544
EOF
STUB

cat >"$sandbox/bin/time-bsd" <<'STUB'
#!/bin/sh
[ "$1" = "-l" ] || exit 64
shift
"$@" || exit $?
cat >&2 <<'EOF'
        6.97 real         6.51 user         0.33 sys
          3188637696  maximum resident set size
EOF
STUB

# Passes the GNU probe (the probe runs `true`) but writes no stats for a real
# run — a measurement the host never took.
cat >"$sandbox/bin/time-silent" <<'STUB'
#!/bin/sh
[ "$1" = "-v" ] && [ "$2" = "-o" ] || exit 64
out=$3
shift 3
"$@" || exit $?
if [ "$1" = true ]; then
	printf 'Maximum resident set size (kbytes): 1\n' >"$out"
else
	: >"$out"
fi
STUB

cat >"$sandbox/bin/time-none" <<'STUB'
#!/bin/sh
echo "time-none: not a time(1)" >&2
exit 64
STUB

cat >"$sandbox/sysctl-ok/sysctl" <<'STUB'
#!/bin/sh
echo "{ 1.00 5.00 15.00 }"
STUB
cat >"$sandbox/sysctl-broken/sysctl" <<'STUB'
#!/bin/sh
exit 1
STUB

printf '0.11 0.22 0.33 1/123 456\n' >"$sandbox/loadavg"
chmod +x "$sandbox/bin/cargo" "$sandbox/bin/time-gnu" "$sandbox/bin/time-bsd" \
	"$sandbox/bin/time-silent" "$sandbox/bin/time-none" \
	"$sandbox/sysctl-ok/sysctl" "$sandbox/sysctl-broken/sysctl" \
	"$sandbox/target/release/relate" "$sandbox/target-one/release/relate"

run_ab() { # $1 = time stub, $2 = sysctl dir, $3 = proc loadavg, $4 = target dir; rest = script args
	time_stub=$1
	sysctl_dir=$2
	proc_loadavg=$3
	target_dir=$4
	shift 4
	PATH="$sysctl_dir:$sandbox/bin:$PATH" \
		TMPDIR="$sandbox/tmp" \
		CARGO_TARGET_DIR="$target_dir" \
		VORTEX_AB_TIME="$time_stub" \
		VORTEX_AB_PROC_LOADAVG="$proc_loadavg" \
		bash "$SCRIPT" "$@"
}

# One JSON line's fields, each expression evaluated over the parsed document
# `d`: the test's own literals, never input data.
json_fields() { # $1 = json line, $2 = comma-separated expressions over d
	printf '%s' "$1" | python3 -c 'import json, sys
d = json.load(sys.stdin)
print(*eval("(" + sys.argv[1] + ",)"))' "$2"
}

# --- the sysctl load source, the GNU time(1) shape -----------------------
gnu_json=$(run_ab "$sandbox/bin/time-gnu" "$sandbox/sysctl-ok" "$sandbox/loadavg" \
	"$sandbox/target" --nodes 50000 2>/dev/null)
[ -n "$gnu_json" ]; tap_check "the GNU run prints one JSON line" $?

got=$(json_fields "$gnu_json" 'd["rss_off_mb"], d["open_off_s"]')
[ "$got" = "327.7 67.03" ]; tap_check "GNU kbytes RSS and h:mm:ss wall normalize (327.7 MB, 67.03 s)" $?

got=$(json_fields "$gnu_json" 'd["whole_node_p50_off_ms"], d["whole_node_p50_on_ms"], d["whole_node_band_ms"], d["whole_node_verdict"]')
[ "$got" = "0.012 0.639 0.512 breach" ]; \
	tap_check "the whole-node p50 medians and ADR-0245 band verdict" $?

got=$(json_fields "$gnu_json" 'd["point_read_p50_off_ms"], d["point_read_p50_on_ms"], d["point_read_band_ms"], d["point_read_verdict"]')
[ "$got" = "0.011 0.122 0.511 pass" ]; \
	tap_check "the point-read p50 medians and ADR-0245 band verdict" $?

got=$(json_fields "$gnu_json" 'd["rss_band_mb"], d["rss_verdict"]')
[ "$got" = "376.9 pass" ]; tap_check "the memory band is 1.15x the store-off RSS" $?

got=$(json_fields "$gnu_json" 'len(d["loads"]), d["loads"][0]["mode"], d["loads"][1]["mode"], d["loads"][0]["loadavg"]')
[ "$got" = "6 off on [1.0, 5.0, 15.0]" ]; \
	tap_check "the sysctl load source stamps all six runs in off/on order" $?

# --- the /proc/loadavg load source, the BSD time(1) shape ----------------
bsd_json=$(run_ab "$sandbox/bin/time-bsd" "$sandbox/sysctl-broken" "$sandbox/loadavg" \
	"$sandbox/target" --nodes 50000 2>/dev/null)
[ -n "$bsd_json" ]; tap_check "the BSD run prints one JSON line" $?

got=$(json_fields "$bsd_json" 'd["rss_off_mb"], d["open_off_s"]')
[ "$got" = "3040.9 6.97" ]; tap_check "BSD byte RSS and the real line normalize (3040.9 MB, 6.97 s)" $?

got=$(json_fields "$bsd_json" 'str(d["loads"][0]["loadavg"])')
[ "$got" = "[0.11, 0.22, 0.33]" ]; tap_check "the /proc/loadavg source reads 1/5/15" $?

# --- refusals, each by name ---------------------------------------------
msg=$(run_ab "$sandbox/bin/time-none" "$sandbox/sysctl-ok" "$sandbox/loadavg" \
	"$sandbox/target" --nodes 50000 2>&1)
st=$?
[ "$st" -ne 0 ]; tap_check "a time(1) that is neither format fails the script" $?
case "$msg" in
*"neither GNU"*) tap_ok "the time(1) refusal names both formats" ;;
*) tap_not_ok "the time(1) refusal names both formats" ;;
esac

msg=$(run_ab "$sandbox/bin/time-gnu" "$sandbox/sysctl-broken" "$sandbox/no-such-loadavg" \
	"$sandbox/target" --nodes 50000 2>&1)
st=$?
[ "$st" -ne 0 ]; tap_check "a host with no load source fails the script" $?
case "$msg" in
*"printed a load average"*) tap_ok "the load refusal names both sources" ;;
*) tap_not_ok "the load refusal names both sources" ;;
esac

msg=$(run_ab "$sandbox/bin/time-silent" "$sandbox/sysctl-ok" "$sandbox/loadavg" \
	"$sandbox/target" --nodes 50000 2>&1)
st=$?
[ "$st" -ne 0 ]; tap_check "a run whose peak-RSS line never matched fails the script" $?
case "$msg" in
*"no peak RSS"*) tap_ok "the unreadable open names the missing peak RSS" ;;
*) tap_not_ok "the unreadable open names the missing peak RSS" ;;
esac

msg=$(run_ab "$sandbox/bin/time-gnu" "$sandbox/sysctl-ok" "$sandbox/loadavg" \
	"$sandbox/target-one" --nodes 50001 2>&1)
st=$?
[ "$st" -ne 0 ]; tap_check "a probe pass without its timings line fails the script" $?
case "$msg" in
*"0 timings lines, expected 1"*) tap_ok "the unreadable probe pass counts its lines" ;;
*) tap_not_ok "the unreadable probe pass counts its lines" ;;
esac

# --- the help text names the flag surface -------------------------------
bash "$SCRIPT" --help | grep -q -- '--key-kind'; \
	tap_check "--help names the key-kind flag" $?
bash "$SCRIPT" --help | grep -q 'VORTEX_AB_PROC_LOADAVG'; \
	tap_check "--help names the load-source override" $?

tap_done
