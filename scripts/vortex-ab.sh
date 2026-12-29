#!/usr/bin/env bash
# The paired Vortex store A/B harness (ADR-1065 point 8), ported from
# feat/vortex-rowgroup-store onto main. One invocation builds the release CLI
# with the vortex-store and parquet features, generates (or reuses) a
# parquet-wide checkpoint of N :Item nodes carrying one promoted key and a
# second property, and runs every probe once per arm per run: the store-off
# arm and the store-on arm alternate, each run gets a fresh copy of the
# checkpoint, and the report is one ratio row per probe (the median execute
# time of each arm and their plain ratio).
#
# `--paired` names the store-off versus store-on comparison. `--paired
# --against-main [REF]` runs the store-off parity A/B instead: this branch's
# CLI with the store off against the CLI built from REF (default
# origin/main), each arm alternating over the same checkpoint.
#
# Each probe runs once per arm per run on a fresh copy (seven runs by
# default), and the report's p50 (median) of its `execute_ms` samples is the
# arm's figure.
#
# Each probe is grouped into a read class, and each class prints its bar beside
# every row: 1.10x store-on over store-off for every class except a scattered
# cold single-id, judged at 1.30x plus the absolute per-statement delta in
# microseconds. Every row also prints both arms' absolute min and p50
# execute_ms. The `--against-main` store-off parity keeps its 1.05x bar on
# every class. A ratio beyond its bar is printed as `slow`, never a nonzero
# exit — reporting only (the sqlite-gate rule). The run fails only on what it
# cannot read back: a failed open, a probe pass whose `--timings` line count
# misses its statements, or a wait4 stats file the wrapper could not write.
#
# The report also carries the resource side of the same probe runs. Every
# probe process is one fresh child of `scripts/vortex-ab-wait4.py`, which
# reports the child's own peak RSS, user+sys CPU seconds and wall seconds from
# `os.wait4` — the path the hosted Linux runner and macOS both take, with no
# `time(1)` flag deciding whether the measurement happens. After the ratio
# table one row per probe prints both arms' median peak RSS (the engine
# process's maximum resident set) on the same checkpoint, closing with a
# PASS/FAIL on whether the second arm stays at or below the first. Every
# checkpoint row carries a string-heavy promoted `tag` column beside the
# numeric key, so that comparison measures string memory too. After it, the
# `agg_count_where` statement loop's CPU seconds (user+sys) over the process's
# wall seconds prints per arm, with the store-on PASS/FAIL against 1.5 — the
# pushed fold is expected to keep more than one core busy. Both are reported,
# never gates.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
RUNS=7
SINGLE_READ_IDS=200
NODES=2000000
KEY_KIND=int
KEY=key
MAIN_REF=
MAIN_COMMIT=
PROC_LOADAVG=${VORTEX_AB_PROC_LOADAVG:-/proc/loadavg}
LOAD_FLAG=13
CPU_WALL_REPEATS=100

# The probes the report carries, in report order, grouped by the class the
# read belongs to (the report prints the class and that class's bar beside
# every row). The read-only aggregate probes (`count(n.key)`,
# `sum(size(keys(n)))`, `sum(size(keys(properties(n))))`) measure the Rust read
# operation, not result rendering; the `properties(n)`/whole-node probes stay
# as the end-to-end rows.
#
#   scattered_single  one id per statement, ids spread across the id range
#   clustered_single  one id per statement, ids inside one row group
#   warm_single       many statements in one process on the same row group
#   batch_read        one statement over an id list (`IN [...]`) or a range
#   sort_key          ORDER BY / DISTINCT projection
#   aggregate         a count/sum/min/max/grouped fold
#   scan_proj         a scan projection / expand / whole-node scan
#   scan_filter       a filtered count
BASE_PROBES="point_scattered point_clustered point_sequential point_warm whole_node count_key sum_keys sum_props batch_in_1 batch_in_10 batch_in_100 batch_in_1000 batch_range batch_read_1000 batch_key_1000 order_asc order_desc distinct whole_scan scan_proj expand_prop filter_scan filter_and filter_or filter_not filter_is_null filter_is_not_null"
AGG_PROBES="count_prop min_prop max_prop avg_prop count_where min_where max_where"

die() { printf 'vortex-ab: %s\n' "$*" >&2; exit 2; }

usage() {
	cat <<'EOF'
usage: scripts/vortex-ab.sh [--paired] [--nodes N] [--key-kind int|float|string]
       scripts/vortex-ab.sh --paired --against-main [REF]

Build the release relate CLI with the vortex-store and parquet features,
generate (or reuse) a parquet-wide checkpoint of N :Item nodes carrying one
promoted key and a second property, and run every probe once per arm per run,
the store-off and store-on arms alternating and each run on a fresh copy of
the checkpoint. The report is one row per probe: the probe's read class, that
class's bar, both arms' absolute min and p50 execute_ms, the absolute
per-statement delta, and the min and p50 ratio of store-on over store-off
beside their verdicts. The store-on run also prints its store-side read
counters per probe (leaf-cache hits/misses/evictions, chunk decodes, cursor vs
decoded single cells).

The report also carries the resource side of the same runs: per probe, both
arms' median peak RSS of the engine process (one fresh child per run through
scripts/vortex-ab-wait4.py, `os.wait4`, on the same checkpoint) and a
PASS/FAIL on whether the second arm stays at or below the first; then the
agg_count_where statement loop's CPU seconds (user+sys) over wall seconds
per arm, with the store-on PASS/FAIL against 1.5. Every checkpoint row
carries a string-heavy promoted `tag` column, so the RSS comparison measures
string memory too. The report names the checkpoint's node count and, under
--against-main, the ref commit the main-ref arm was built from.

--against-main runs the store-off parity A/B instead: this branch's CLI with
the store off against the CLI built from REF (default origin/main), the same
runs per arm over the same checkpoint, one row per probe (branch / main). The
main-ref CLI is built once into `$VORTEX_AB_MAIN_TARGET` and reused while
REF's commit is unchanged.

The judgment is the class's bar: 1.10x store-on over store-off for every class
except a scattered cold single-id (1.30x plus its absolute delta per
statement); a store-off arm within 1.05x the main-ref arm. A ratio past its bar
prints `slow` in the row; it never fails the run. The 1-minute load average
before every run is recorded on stderr and a run above load 13 is flagged.

  --paired                 the store-off versus store-on comparison (default)
  --nodes N                node count of the checkpoint (default 2000000, at least 200)
  --key-kind KIND          the promoted key's value kind: int, float or string
                           (default int)
  --against-main [REF]     compare this branch's store-off CLI against REF's
                           CLI (default origin/main) instead of the off/on arms
  -h, --help               print this help

env:
  TMPDIR                  the checkpoint cache lives at
                          $TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>
  CARGO_TARGET_DIR        cargo's build output; the CLI is read from
                          <CARGO_TARGET_DIR>/release/relate
  VORTEX_AB_MAIN_TARGET   the main-ref build's cargo target dir, under
                          $TMPDIR/relate-vortex-ab by default
  VORTEX_AB_PROC_LOADAVG  the load-average file the sysctl probe falls back
                          to (default /proc/loadavg)
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--paired) shift ;;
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
		--against-main)
			# The ref is optional: the next word is the ref unless it is a
			# flag or absent, so `--against-main` alone means origin/main.
			MAIN_REF=origin/main
			if [ $# -ge 2 ] && [ "${2#-}" = "$2" ]; then
				MAIN_REF=$2
				shift
			fi
			shift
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
NODES=$((10#$NODES))
[ "$NODES" -ge "$SINGLE_READ_IDS" ] \
	|| die "node count must be at least $SINGLE_READ_IDS (got '$NODES')"
case "$RUNS" in
	'' | *[!0-9]* | 0) die "run count must be a positive integer (got '$RUNS')" ;;
esac
RUNS=$((10#$RUNS))

case "$KEY_KIND" in

	int) VALUE='i'; DATASET_KEY='numeric key' ;;
	float) VALUE='toFloat(i)'; DATASET_KEY='numeric key' ;;
	string) VALUE='toString(i)'; DATASET_KEY='string key' ;;
	*) die "--key-kind must be int, float or string (got '$KEY_KIND')" ;;
esac

# The filtered scan's literal, spelled for the key's kind so the predicate is
# the same range on every kind.
case "$KEY_KIND" in
	int) FILTER_LIT=$((NODES / 2)); FILTER_LIT2=$((NODES / 2 + 1)); WHERE_LIT=60 ;;
	float) FILTER_LIT="$((NODES / 2)).0"; FILTER_LIT2="$((NODES / 2 + 1)).0"; WHERE_LIT=60.0 ;;
	string) FILTER_LIT="'$((NODES / 2))'"; FILTER_LIT2="'$((NODES / 2 + 1))'"; WHERE_LIT="'60'" ;;
esac

# A string key carries no avg: the aggregate raises over strings, so its
# probe is skipped rather than aborting the run.
if [ "$KEY_KIND" = string ]; then
	AGG_PROBES="count_prop min_prop max_prop count_where min_where max_where"
fi
PROBES="$BASE_PROBES"
for p in $AGG_PROBES; do PROBES="$PROBES agg_$p"; done
PROBES="$PROBES group_agg group_agg_labels group_agg_id group_agg_expr"

# The load source, probed once on observed output: macOS prints
# `{ 1.00 5.00 15.00 }`, Linux's /proc/loadavg `1.00 5.00 15.00 1/123 456`.
if raw=$(sysctl -n vm.loadavg 2>/dev/null) \
	&& printf '%s\n' "$raw" | grep -Eq '^\{ [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? \}$'; then
	LOAD_SOURCE=sysctl
elif [ -r "$PROC_LOADAVG" ] \
	&& grep -Eq '^[0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)? [0-9]+(\.[0-9]+)?( |$)' "$PROC_LOADAVG"; then
	LOAD_SOURCE=proc
else
	die "neither 'sysctl -n vm.loadavg' nor $PROC_LOADAVG printed a load average"
fi

# The run's 1-minute load average on stdout.
load1() {
	case "$LOAD_SOURCE" in
		sysctl) sysctl -n vm.loadavg | awk '{ print $2 }' ;;
		proc) cut -d' ' -f1 "$PROC_LOADAVG" ;;
	esac
}

# Above the flag line: exit 0 true, 1 false. The variable is `observed`, not
# `load`: gawk reserves `load` for its extension loader and refuses it as a
# -v variable name ("cannot use gawk builtin `load' as variable name"), which
# made every comparison fail and silently disabled the load warnings.
load_high() { # $1 = the run's 1-minute load average
	awk -v observed="$1" -v flag="$LOAD_FLAG" 'BEGIN { exit !(observed + 0 > flag + 0) }'
}

# Every measured process is one fresh child of the wait4 wrapper: `os.wait4`
# reports the child's own peak RSS (KiB after the macOS byte normalization)
# and user+sys CPU on every POSIX host, so the hosted Linux runner — whose
# `time(1)` has no `-v` — and macOS take the same path. Probed once on
# observed output like the load source: a host that cannot report leaves the
# resource sections as printed skip lines naming that reason, never a 127
# misread as a failed probe.
MEASURE=$ROOT/scripts/vortex-ab-wait4.py
MEASURE_SKIP=
if ! command -v python3 >/dev/null 2>&1; then
	MEASURE_SKIP="python3 is not on PATH"
elif ! measure_err=$(python3 "$MEASURE" /dev/null -- true 2>&1 >/dev/null); then
	MEASURE_SKIP=${measure_err%%$'\n'*}
	[ -n "$MEASURE_SKIP" ] || MEASURE_SKIP="the wait4 wrapper could not be started"
fi
if [ -n "$MEASURE_SKIP" ]; then
	printf 'vortex-ab: cannot measure peak RSS and CPU (%s); the RSS and CPU/wall sections will print a skip line\n' \
		"$MEASURE_SKIP" >&2
fi

TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
case "$TARGET_DIR" in
	/*) ;;
	*) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN=$TARGET_DIR/release/relate
MAIN_BIN=
CACHE_ROOT="${TMPDIR:-/tmp}/relate-vortex-ab"

printf 'vortex-ab: building the release CLI (vortex-store, parquet)\n' >&2
(
	cd "$ROOT"
	cargo build --release -p relate-cli --features vortex-store,parquet >&2
)
[ -x "$BIN" ] || die "no release CLI at $BIN"

# The main-ref CLI for the store-off A/B: the ref's tree exported under TMPDIR
# and built into its own target dir, so the two arms never share cargo
# artifacts (a two-ref run that shares one target dir measures one binary
# twice). Same feature pair as the branch build, so the store-off arms differ
# in source, not in compiled features.
build_main() {
	local tag target src stamp want
	tag=$(printf '%s' "$MAIN_REF" | tr '/:' '__')
	src=$CACHE_ROOT/tree-$tag
	target=${VORTEX_AB_MAIN_TARGET:-$CACHE_ROOT/target-$tag}
	MAIN_BIN=$target/release/relate
	stamp=$target/ref-stamp
	want=$(git -C "$ROOT" rev-parse "$MAIN_REF") || die "cannot resolve $MAIN_REF"
	MAIN_COMMIT=$want
	# Built once per commit: a later invocation reuses the binary and the
	# exported tree, so the main-ref arm never pays a cold rebuild.
	if [ -x "$MAIN_BIN" ] && [ "$(cat "$stamp" 2>/dev/null)" = "$want" ]; then
		printf 'vortex-ab: reusing the CLI built at %s (%s)\n' "$MAIN_REF" "$want" >&2
		return
	fi
	mkdir -p "$CACHE_ROOT"
	if [ "$(cat "$src/.ab-ref" 2>/dev/null)" != "$want" ]; then
		rm -rf "$src"
		mkdir -p "$src"
		git -C "$ROOT" archive "$want" | tar -x -C "$src" \
			|| die "cannot export $MAIN_REF from $ROOT"
		printf '%s\n' "$want" >"$src/.ab-ref"
	fi
	printf 'vortex-ab: building the CLI at %s (%s)\n' "$MAIN_REF" "$want" >&2
	(
		cd "$src"
		CARGO_TARGET_DIR=$target cargo build --release -p relate-cli \
			--features vortex-store,parquet >&2
	)
	[ -x "$MAIN_BIN" ] || die "no release CLI at $MAIN_BIN"
	printf '%s\n' "$want" >"$stamp"
}
if [ -n "$MAIN_REF" ]; then
	build_main
fi

# The report names what it measured: the checkpoint's node count and key kind,
# and — under `--against-main` — the ref commit the main-ref arm was built
# from. The earlier lane recorded that commit in a log only, so a report could
# not say which main it was compared against.
printf 'vortex-ab: dataset: nodes=%s, %s (--key-kind %s) beside a string-heavy tag\n' \
	"$NODES" "$DATASET_KEY" "$KEY_KIND"
if [ -n "$MAIN_REF" ]; then
	printf 'vortex-ab: against-main arm: %s @ %s\n' "$MAIN_REF" "$MAIN_COMMIT"
else
	printf 'vortex-ab: against-main arm: none (store-off vs store-on)\n'
fi

CACHE=$CACHE_ROOT/checkpoint-$NODES-$KEY_KIND
STAMP="nodes=$NODES kind=$KEY_KIND key=$KEY grp=grp tag=str rel=NEXT"

# One node row per id, every row carrying the promoted key, an int property, a
# string-heavy `tag` (each about 60 bytes, so the RSS comparison measures
# string memory on every row, not per-node integers) and a self-loop `:NEXT`
# relationship: parquet-wide promotion (ADR-0534) derives the p_<key>, p_grp
# and p_tag columns from exactly this shape, the int property backs the
# two-key AND probe, and the self-loop backs the expand-then-property read
# without changing the node count.
STMT="UNWIND range(0, $((NODES - 1))) AS i CREATE (n:Item {$KEY: $VALUE, grp: i % 4, tag: 'item-' + toString(i) + '-' + toString(i * 7919) + '-the-quick-brown-fox-jumps-over-the-lazy-dog'})-[:NEXT]->(n)"

# The checkpoint's rows and parts are the promise the A/B rests on: a store
# over a truncated, relationship-less or non-parquet checkpoint would measure
# the wrong thing.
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
rels = store.get("rel_parts") or []
if not rels:
    sys.exit("vortex-ab: the checkpoint has no relationship parts")
if sum(part["rows"] for part in rels) != nodes:
    sys.exit("vortex-ab: the checkpoint's relationship rows do not match its nodes")
PY
	# The string-heavy `tag` column is the RSS comparison's premise: a
	# checkpoint generated without it would pass the row counts above and
	# measure integer memory only.
	local tag_count
	tag_count=$(env -u RELATE_PREVIEW "$BIN" query \
		'MATCH (n:Item) RETURN count(n.tag) AS c' --database "$1" --read-only --jsonl \
		| sed -n 's/^{"c":\([0-9][0-9]*\)}$/\1/p' | head -n 1)
	[ "$tag_count" = "$NODES" ] \
		|| die "the checkpoint's string-heavy tag column is not on every row (count '${tag_count:-?}', expected $NODES)"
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

# The single-read probe's ids: SINGLE_READ_IDS distinct ids spread evenly
# across the checkpoint's id range, each its own statement so one execution's
# execute time is one sample.
single_read_ids() {
	awk -v n="$NODES" -v k="$SINGLE_READ_IDS" \
		'BEGIN { for (i = 0; i < k; i++) print int(i * (n - 1) / (k - 1)) }'
}

# The clustered probe's ids: SINGLE_READ_IDS ascending ids inside one row
# group (group 10 at the store's 8192-row group size), so every point read
# touches the same decoded group but not the first one.
clustered_read_ids() {
	awk -v k="$SINGLE_READ_IDS" 'BEGIN { base = 81920; for (i = 0; i < k; i++) print base + i }'
}

# The sequential probe's ids: SINGLE_READ_IDS ascending ids from the start.
sequential_read_ids() {
	awk -v k="$SINGLE_READ_IDS" 'BEGIN { for (i = 0; i < k; i++) print i }'
}

# The warm probe's ids: the same 10 ids repeated, each statement its own
# execution in one process, so the decoded group and its typed column are warm
# after the first few reads.
warm_read_ids() {
	awk 'BEGIN { for (r = 0; r < 20; r++) for (i = 0; i < 10; i++) print i }'
}

# A scattered id list of `$1` ids over the whole range, comma-joined for an
# `IN [...]` predicate.
scattered_id_list() {
	awk -v n="$NODES" -v k="$1" 'BEGIN {
		s = ""
		for (i = 0; i < k; i++) {
			id = (k > 1) ? int(i * (n - 1) / (k - 1)) : int((n - 1) / 2)
			s = s (i ? ", " : "") id
		}
		print s
	}'
}

# The probes' statement inputs, one statement per line, fed on stdin so a
# many-statement input never meets an argv limit. The single-read probes read
# one id per statement (the whole node's properties, or the one promoted key);
# every other probe is one statement. `ORDER BY`/`LIMIT` keep each capped
# result a deterministic row set.
write_fixtures() { # $1 = the fixture directory
	local dir=$1 id
	mkdir -p "$dir"
	: >"$dir/whole_node.cypher"
	for id in $(single_read_ids); do
		printf 'MATCH (n) WHERE id(n) = %s RETURN properties(n);\n' "$id" >>"$dir/whole_node.cypher"
	done
	: >"$dir/point_scattered.cypher"
	for id in $(single_read_ids); do
		printf 'MATCH (n) WHERE id(n) = %s RETURN n.%s;\n' "$id" "$KEY" >>"$dir/point_scattered.cypher"
	done
	: >"$dir/point_clustered.cypher"
	for id in $(clustered_read_ids); do
		printf 'MATCH (n) WHERE id(n) = %s RETURN n.%s;\n' "$id" "$KEY" >>"$dir/point_clustered.cypher"
	done
	: >"$dir/point_sequential.cypher"
	for id in $(sequential_read_ids); do
		printf 'MATCH (n) WHERE id(n) = %s RETURN n.%s;\n' "$id" "$KEY" >>"$dir/point_sequential.cypher"
	done
	: >"$dir/point_warm.cypher"
	for id in $(warm_read_ids); do
		printf 'MATCH (n) WHERE id(n) = %s RETURN n.%s;\n' "$id" "$KEY" >>"$dir/point_warm.cypher"
	done
	# The read-only aggregate probes: the Rust read operation, not the map the
	# engine would build for `RETURN properties(n)`.
	printf 'MATCH (n) RETURN count(n.%s);\n' "$KEY" >"$dir/count_key.cypher"
	printf 'MATCH (n) RETURN sum(size(keys(n)));\n' >"$dir/sum_keys.cypher"
	printf 'MATCH (n) RETURN sum(size(keys(properties(n))));\n' >"$dir/sum_props.cypher"
	# The batch read over an `IN [...]` id list (scattered) at four widths, and
	# a contiguous range — each one statement, returning a count so no result
	# map is built.
	for w in 1 10 100 1000; do
		printf 'MATCH (n) WHERE id(n) IN [%s] RETURN count(n.%s);\n' \
			"$(scattered_id_list "$w")" "$KEY" >"$dir/batch_in_$w.cypher"
	done
	printf 'MATCH (n) WHERE id(n) >= 100000 AND id(n) < 101000 RETURN count(n.%s);\n' \
		"$KEY" >"$dir/batch_range.cypher"
	printf 'UNWIND range(0, 999) AS i WITH collect(i) AS ids MATCH (n:Item) WHERE id(n) IN ids RETURN properties(n);\n' \
		>"$dir/batch_read_1000.cypher"
	printf 'UNWIND range(0, 999) AS i WITH collect(i) AS ids MATCH (n:Item) WHERE id(n) IN ids RETURN n.%s;\n' \
		"$KEY" >"$dir/batch_key_1000.cypher"
	printf 'MATCH (n:Item) RETURN n.%s ORDER BY n.%s LIMIT 10;\n' "$KEY" "$KEY" \
		>"$dir/order_asc.cypher"
	printf 'MATCH (n:Item) RETURN n.%s ORDER BY n.%s DESC LIMIT 10;\n' "$KEY" "$KEY" \
		>"$dir/order_desc.cypher"
	printf 'MATCH (n:Item) RETURN DISTINCT n.%s ORDER BY n.%s;\n' "$KEY" "$KEY" \
		>"$dir/distinct.cypher"
	printf 'MATCH (n) RETURN n LIMIT 10000;\n' >"$dir/whole_scan.cypher"
	printf 'MATCH (n) RETURN n.%s LIMIT 100000;\n' "$KEY" >"$dir/scan_proj.cypher"
	printf 'MATCH (n:Item)-[:NEXT]->(m) RETURN m.%s LIMIT 10000;\n' "$KEY" \
		>"$dir/expand_prop.cypher"
	printf 'MATCH (n:Item) WHERE n.%s < %s RETURN count(n);\n' "$KEY" "$FILTER_LIT" \
		>"$dir/filter_scan.cypher"
	printf 'MATCH (n:Item) WHERE n.%s >= %s AND n.grp = 1 RETURN count(n);\n' "$KEY" "$FILTER_LIT" \
		>"$dir/filter_and.cypher"
	printf 'MATCH (n:Item) WHERE n.%s = %s OR n.%s = %s RETURN count(n);\n' \
		"$KEY" "$FILTER_LIT" "$KEY" "$FILTER_LIT2" >"$dir/filter_or.cypher"
	printf 'MATCH (n:Item) WHERE NOT n.%s = %s RETURN count(n);\n' "$KEY" "$FILTER_LIT" \
		>"$dir/filter_not.cypher"
	printf 'MATCH (n:Item) WHERE n.%s IS NULL RETURN count(n);\n' "$KEY" \
		>"$dir/filter_is_null.cypher"
	printf 'MATCH (n:Item) WHERE n.%s IS NOT NULL RETURN count(n);\n' "$KEY" \
		>"$dir/filter_is_not_null.cypher"
	# The aggregate pushdown probes: grouped by the promoted key property, and
	# ungrouped under a clause `WHERE` on the key. `ORDER BY` keeps the grouped
	# rows deterministic under the CLI's row cap.
	local f body
	for body in $AGG_PROBES; do
		f=${body%_*}
		case "$body" in
			*_prop)
				printf 'MATCH (n:Item) RETURN n.%s AS k, %s(n.%s) AS v ORDER BY k;\n' \
					"$KEY" "$f" "$KEY" >"$dir/agg_$body.cypher"
				;;
			*_where)
				printf 'MATCH (n:Item) WHERE n.%s > %s RETURN %s(n.%s) AS v;\n' \
					"$KEY" "$WHERE_LIT" "$f" "$KEY" >"$dir/agg_$body.cypher"
				;;
		esac
	done
	# The CPU-over-wall loop: the `agg_count_where` statement repeated, so the
	# process's wall clock covers the statement loop instead of one call's
	# startup. It is not a probe; only `cpu_wall_report` reads it.
	: >"$dir/agg_count_where_loop.cypher"
	for _ in $(seq 1 "$CPU_WALL_REPEATS"); do
		cat "$dir/agg_count_where.cypher" >>"$dir/agg_count_where_loop.cypher"
	done
	# The group probes: the expression-operand grouping aggregate (sum(id(n))
	# is the operand the pushed fold declines), and the three grouping keys the
	# store's parts cannot answer — the node label, the id, and an arithmetic
	# expression over the second property.
	printf 'MATCH (n:Item) RETURN n.%s AS k, count(n) AS c, sum(id(n)) AS s ORDER BY k;\n' \
		"$KEY" >"$dir/group_agg.cypher"
	printf 'MATCH (n:Item) RETURN labels(n) AS l, count(n) AS c ORDER BY l;\n' \
		>"$dir/group_agg_labels.cypher"
	printf 'MATCH (n:Item) RETURN id(n) AS i, count(n) AS c ORDER BY i;\n' \
		>"$dir/group_agg_id.cypher"
	printf 'MATCH (n:Item) RETURN n.grp %% 2 AS b, count(n) AS c ORDER BY b;\n' \
		>"$dir/group_agg_expr.cypher"
}
write_fixtures "$RUNS_DIR/fixtures"

probe_expected() { # $1 = probe -> its statements' count
	case "$1" in
		whole_node | point_scattered | point_clustered | point_sequential) echo "$SINGLE_READ_IDS" ;;
		point_warm) echo 200 ;;
		*) echo 1 ;;
	esac
}

# The binary and flag one arm runs: `off` is this branch's CLI with the store
# off, `on` the same CLI with `--vortex-store`, `main` the ref's CLI run
# store-off (no flag).
arm_bin() {
	case "$1" in
		main) printf '%s' "$MAIN_BIN" ;;
		*) printf '%s' "$BIN" ;;
	esac
}
arm_flag() {
	case "$1" in
		on) printf '%s' --vortex-store ;;
		*) printf '%s' '' ;;
	esac
}

# A probe's per-statement execute times from its own process, one value per
# line: stdin carries the statement file, and every statement's `--timings`
# line is one sample. A failed pass and a pass whose line count misses the
# fixture are both refusals, never a silently short distribution. The same
# fresh process carries the arm's peak RSS sample, read from the wait4
# wrapper's stats file for exactly that child.
probe_samples() { # $1 = checkpoint copy, $2 = off|on|main, $3 = run, $4 = probe
	local out="$RUNS_DIR/$2-$3-$4.jsonl" err="$RUNS_DIR/$2-$3-$4.err" \
		stats="$RUNS_DIR/stats-$2-$3-$4" flag bin rss _user _sys _wall cmd
	flag=$(arm_flag "$2")
	bin=$(arm_bin "$2")
	cmd=(env -u RELATE_PREVIEW "$bin" query --database "$1" --read-only)
	if [ -n "$flag" ]; then
		cmd+=("$flag")
	fi
	cmd+=(--jsonl --timings)
	if [ -n "$MEASURE_SKIP" ]; then
		if ! "${cmd[@]}" <"$RUNS_DIR/fixtures/$4.cypher" >"$out" 2>"$err"; then
			sed -n '1,20p' "$out" "$err" >&2
			die "store-$2 run $3 probe $4 failed"
		fi
	else
		if ! python3 "$MEASURE" "$stats" -- "${cmd[@]}" \
			<"$RUNS_DIR/fixtures/$4.cypher" >"$out" 2>"$err"; then
			sed -n '1,20p' "$out" "$err" >&2
			die "store-$2 run $3 probe $4 failed"
		fi
		read -r rss _user _sys _wall <"$stats" \
			|| die "store-$2 run $3 probe $4: no wait4 stats in $stats"
		printf '%s\n' "$rss" >>"$RUNS_DIR/rss-$4-$2"
	fi
	local values count expected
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
	expected=$(probe_expected "$4")
	[ "$count" -eq "$expected" ] \
		|| die "store-$2 run $3 probe $4: $count timings lines, expected $expected"
	[ -z "$values" ] || printf '%s\n' "$values" | tr ' ' '\n'
}

load_warnings=0
run_one() { # $1 = off|on|main, $2 = run number
	local mode=$1 run=$2 dir="$RUNS_DIR/$1-$2" flag bin load
	flag=$(arm_flag "$mode")
	bin=$(arm_bin "$mode")
	cp -R "$CACHE" "$dir"
	load=$(load1)
	printf 'vortex-ab: %s run %s: 1-min load %s\n' "$mode" "$run" "$load" >&2
	if load_high "$load"; then
		load_warnings=$((load_warnings + 1))
		printf 'vortex-ab: LOAD WARNING: %s run %s 1-min load %s exceeds %s\n' \
			"$mode" "$run" "$load" "$LOAD_FLAG" >&2
	fi
	local probe
	for probe in $PROBES; do
		probe_samples "$dir" "$mode" "$run" "$probe" >>"$RUNS_DIR/samples-$probe-$mode"
	done
}

# Nearest-rank percentile of the numbers on stdin; p50 is the median.
percentile() { # $1 = q (0-100)
	sort -n | awk -v q="$1" '
		{ v[++n] = $1 }
		END {
			if (n == 0) { exit 1 }
			rank = int((q * n + 99) / 100)
			if (rank < 1) rank = 1
			if (rank > n) rank = n
			print v[rank]
		}'
}
median() { # $1 = probe, $2 = off|on|main -> median execute time, ms
	percentile 50 <"$RUNS_DIR/samples-$1-$2"
}
minimum() { # $1 = probe, $2 = off|on|main -> fastest execute time, ms
	percentile 0 <"$RUNS_DIR/samples-$1-$2"
}
rss_median() { # $1 = probe, $2 = off|on|main -> median peak RSS, KiB
	percentile 50 <"$RUNS_DIR/rss-$1-$2"
}

# The class a probe belongs to — the report prints it, and the class picks the
# bar. Every class is judged at 1.10x except a scattered cold single-id, which
# is judged at 1.30x plus the absolute per-statement delta it prints.
probe_class() { # $1 = probe
	case "$1" in
		point_scattered) echo scattered_single ;;
		point_clustered | point_sequential | point_warm) echo clustered_single ;;
		batch_*) echo batch_read ;;
		order_asc | order_desc | distinct) echo sort_key ;;
		agg_* | group_* | count_key | sum_keys | sum_props) echo aggregate ;;
		filter_*) echo scan_filter ;;
		*) echo scan_proj ;;
	esac
}

# The bar for a class. A scattered cold single-id is judged at 1.30x; every
# other class at 1.10x. The `--against-main` store-off parity keeps its 1.05x
# bar on every class.
class_bar() { # $1 = class, $2 = mode base (1 or 0 -> parity)
	if [ "${2:-0}" = 1 ]; then
		echo 1.05
		return
	fi
	case "$1" in
		scattered_single) echo 1.30 ;;
		*) echo 1.10 ;;
	esac
}

# `second / first` for one statistic, with the bar verdict.
stat_ratio() { # $1 = first value, $2 = second value, $3 = bar
	awk -v a="$1" -v b="$2" -v bar="$3" 'BEGIN {
		if (a + 0 == 0) { print "0.000 slow"; exit }
		r = b / a
		printf "%.3f %s", r, (r > bar + 0) ? "slow" : "pass"
	}'
}

# The absolute per-statement delta in microseconds: second minus first, p50.
delta_us() { # $1 = first ms, $2 = second ms
	awk -v a="$1" -v b="$2" 'BEGIN { printf "%+.1f", (b - a) * 1000.0 }'
}

# The paired report: one row per probe over the two arms, the first arm as the
# reference. Each row prints the class, that class's bar, each arm's absolute
# p50 and min execute_ms, the absolute scattered delta, and the min and p50
# ratios with verdicts. The second arm is store-on for the off/on A/B and this
# branch's store-off for the store-off parity A/B.
paired_report() { # $1 = first arm, $2 = second arm, $3 = parity (1) or class bars (0)
	local probe class bar f_min f_p50 s_min s_p50 min_ratio min_verdict p50_ratio p50_verdict row delta
	printf '%-18s %-16s %4s %9s %9s %9s %9s %8s %7s %-5s %7s %s\n' \
		probe class bar "${1}_min" "${1}_p50" "${2}_min" "${2}_p50" delta_us min "" p50 verdict
	for probe in $PROBES; do
		class=$(probe_class "$probe")
		bar=$(class_bar "$class" "${3:-0}")
		f_min=$(minimum "$probe" "$1")
		f_p50=$(median "$probe" "$1")
		s_min=$(minimum "$probe" "$2")
		s_p50=$(median "$probe" "$2")
		row=$(stat_ratio "$f_min" "$s_min" "$bar")
		read -r min_ratio min_verdict <<<"$row"
		row=$(stat_ratio "$f_p50" "$s_p50" "$bar")
		read -r p50_ratio p50_verdict <<<"$row"
		delta=$(delta_us "$f_p50" "$s_p50")
		printf '%-18s %-16s %4s %9s %9s %9s %9s %8s %7s %-5s %7s %s\n' \
			"$probe" "$class" "$bar" "$f_min" "$f_p50" "$s_min" "$s_p50" "$delta" \
			"$min_ratio" "$min_verdict" "$p50_ratio" "$p50_verdict"
	done
	if [ "$load_warnings" -gt 0 ]; then
		printf 'vortex-ab: load warnings: %s run(s) above %s\n' "$load_warnings" "$LOAD_FLAG" >&2
	else
		printf 'vortex-ab: load warnings: none (all runs at or below %s)\n' "$LOAD_FLAG" >&2
	fi
}

# The store-side read counters (leaf-cache hits/misses/evictions, chunk
# decodes, cursor vs decoded single cells) for one store-on run of each probe,
# on a fresh copy: the CLI prints one `vortex-counters {json}` line to stderr
# when RELATE_VORTEX_COUNTERS is set. Printed after the ratio report; best
# effort — a build without the counter print contributes no row.
counter_report() {
	[ -x "$BIN" ] || return 0
	printf 'vortex-ab: store-on read counters per probe (one run)\n' >&2
	printf '%-18s %9s %9s %9s %9s %9s %9s\n' \
		probe hits misses evicts decodes cursor decoded
	local probe dir line json
	for probe in $PROBES; do
		dir="$RUNS_DIR/counters-$probe"
		cp -R "$CACHE" "$dir" 2>/dev/null || continue
		line=$(env -u RELATE_PREVIEW RELATE_VORTEX_COUNTERS=1 \
			"$BIN" query --database "$dir" --read-only --vortex-store --jsonl \
			<"$RUNS_DIR/fixtures/$probe.cypher" 2>&1 >/dev/null \
			| grep '^vortex-counters ' | tail -1)
		rm -rf "$dir"
		[ -n "$line" ] || continue
		json=${line#vortex-counters }
		python3 - "$probe" "$json" <<'PY'
import json
import sys

probe = sys.argv[1]
c = json.loads(sys.argv[2])
print("%-18s %9d %9d %9d %9d %9d %9d" % (
    probe, c["leaf_hits"], c["leaf_misses"], c["leaf_evictions"],
    c["chunk_decodes"], c["cursor_cells"], c["decoded_cells"]))
PY
	done
}

arm_label() { # $1 = off|on|main -> the report's column name for the arm
	case "$1" in
		off) printf 'store-off' ;;
		on) printf 'store-on' ;;
		main) printf 'main-ref' ;;
	esac
}

# `second <= first` on the peak RSS, with the plain ratio.
rss_verdict() { # $1 = first KiB, $2 = second KiB
	awk -v a="$1" -v b="$2" 'BEGIN {
		if (a + 0 == 0) { print "0.000 FAIL"; exit }
		r = b / a
		printf "%.3f %s", r, (b + 0 <= a + 0) ? "PASS" : "FAIL"
	}'
}

# The engine process's peak RSS per probe, the median of the runs, both arms
# on the same checkpoint: the second arm should not carry more resident memory
# than the first over the same rows. One row per probe plus a PASS/FAIL line
# naming how many probes the second arm stays at or below the first on. Every
# probe's process is one fresh child per run (the wait4 wrapper), so the
# median is over the same run count as the timings.
rss_report() { # $1 = first arm, $2 = second arm
	if [ -n "$MEASURE_SKIP" ]; then
		printf 'vortex-ab: peak-RSS report skipped: %s\n' "$MEASURE_SKIP"
		return
	fi
	printf 'vortex-ab: peak RSS of the engine process per probe (median of %s runs, KiB; nodes=%s, %s + string-heavy tag)\n' \
		"$RUNS" "$NODES" "$DATASET_KEY"
	printf '%-18s %12s %12s %7s %s\n' probe "${1}_rss_kb" "${2}_rss_kb" ratio verdict
	local probe first second row ratio verdict at_or_below=0 over=0 over_names=
	for probe in $PROBES; do
		first=$(rss_median "$probe" "$1")
		second=$(rss_median "$probe" "$2")
		[ -n "$first" ] && [ -n "$second" ] \
			|| die "probe $probe: no peak-RSS samples for the $1/$2 arms"
		row=$(rss_verdict "$first" "$second")
		read -r ratio verdict <<<"$row"
		if [ "$verdict" = PASS ]; then
			at_or_below=$((at_or_below + 1))
		else
			over=$((over + 1))
			over_names="$over_names $probe"
		fi
		printf '%-18s %12s %12s %7s %s\n' "$probe" "$first" "$second" "$ratio" "$verdict"
	done
	local overall=PASS
	if [ "$over" -gt 0 ]; then
		overall=FAIL
	fi
	printf 'vortex-ab: RSS verdict: %s <= %s on %s/%s probes: %s' \
		"$(arm_label "$2")" "$(arm_label "$1")" "$at_or_below" "$((at_or_below + over))" \
		"$overall"
	if [ "$over" -gt 0 ]; then
		printf ' (%s over:%s)' "$over" "$over_names"
	fi
	printf '\n'
}

# The CPU-over-wall bar: the store-on statement loop is expected to keep more
# than one core busy, so user+sys over wall is expected at or above 1.5.
cpu_wall_verdict() { # $1 = CPU seconds, $2 = wall seconds
	awk -v c="$1" -v w="$2" 'BEGIN {
		if (w + 0 == 0) { print "0.000 FAIL"; exit }
		r = c / w
		printf "%.3f %s", r, (r >= 1.5) ? "PASS" : "FAIL"
	}'
}

# One arm's CPU seconds (user+sys) and wall seconds for the `agg_count_where`
# statement loop: one fresh process over `CPU_WALL_REPEATS` copies of the
# statement, on a fresh copy of the checkpoint, measured by the wait4 wrapper
# (the process's own rusage, the same path the probe samples take).
cpu_wall_measure() { # $1 = off|on -> "cpu_s wall_s"
	local dir="$RUNS_DIR/cpu-wall-$1" err="$RUNS_DIR/cpu-wall-$1.err" \
		stats="$RUNS_DIR/cpu-wall-$1.stats" flag bin user sys wall _rss cmd
	flag=$(arm_flag "$1")
	bin=$(arm_bin "$1")
	cp -R "$CACHE" "$dir"
	cmd=(env -u RELATE_PREVIEW "$bin" query --database "$dir" --read-only)
	if [ -n "$flag" ]; then
		cmd+=("$flag")
	fi
	cmd+=(--jsonl)
	if ! python3 "$MEASURE" "$stats" -- "${cmd[@]}" \
		<"$RUNS_DIR/fixtures/agg_count_where_loop.cypher" >/dev/null 2>"$err"; then
		sed -n '1,20p' "$err" >&2
		die "agg_count_where CPU/wall measure for the $1 arm failed"
	fi
	rm -rf "$dir"
	read -r _rss user sys wall <"$stats" \
		|| die "agg_count_where CPU/wall measure for the $1 arm: no wait4 stats in $stats"
	printf '%.3f %.3f' "$(awk -v u="$user" -v s="$sys" 'BEGIN { print u + s }')" "$wall"
}

# The `agg_count_where` statement loop's CPU seconds over wall seconds per arm
# (the child's rusage user+sys over its wall) and the second arm's PASS/FAIL
# against 1.5: the pushed fold should keep more than one core busy.
cpu_wall_report() { # $1 = first arm, $2 = second arm (the one the bar judges)
	if [ -n "$MEASURE_SKIP" ]; then
		printf 'vortex-ab: agg_count_where CPU/wall report skipped: %s\n' "$MEASURE_SKIP"
		return
	fi
	printf 'vortex-ab: agg_count_where CPU over wall (user+sys / wall, %s statements per process)\n' \
		"$CPU_WALL_REPEATS"
	printf '%-10s %8s %8s %9s\n' arm cpu_s wall_s cpu/wall
	local arm cpu wall ratio verdict second_ratio second_verdict measured
	for arm in "$1" "$2"; do
		# Assigned first: a `read <<< "$(…)"` would succeed on the empty
		# output of a measurement that died, and report a 0.000 ratio
		# instead of failing the run.
		measured=$(cpu_wall_measure "$arm") \
			|| die "agg_count_where CPU/wall measure for the $arm arm failed"
		read -r cpu wall <<<"$measured"
		read -r ratio verdict <<<"$(cpu_wall_verdict "$cpu" "$wall")"
		printf '%-10s %8s %8s %9s\n' "$(arm_label "$arm")" "$cpu" "$wall" "$ratio"
		if [ "$arm" = "$2" ]; then
			second_ratio=$ratio
			second_verdict=$verdict
		fi
	done
	printf 'vortex-ab: agg_count_where %s cpu/wall: %s (bar 1.5: %s)\n' \
		"$(arm_label "$2")" "$second_ratio" "$second_verdict"
}

# The run loop alternates the arms and their order: off/on, then on/off, then
# off/on … (or main/off, off/main, …), each arm on a fresh copy, so neither
# arm systematically runs in a quieter window on a shared box.
if [ -n "$MAIN_REF" ]; then
	for n in $(seq 1 "$RUNS"); do
		if [ $((n % 2)) -eq 1 ]; then
			run_one main "$n"
			run_one off "$n"
		else
			run_one off "$n"
			run_one main "$n"
		fi
	done
	paired_report main off 1
	rss_report main off
else
	for n in $(seq 1 "$RUNS"); do
		if [ $((n % 2)) -eq 1 ]; then
			run_one off "$n"
			run_one on "$n"
		else
			run_one on "$n"
			run_one off "$n"
		fi
	done
	paired_report off on 0
	rss_report off on
	cpu_wall_report off on
	counter_report
fi
