#!/bin/sh
# Seeded-failure proof for the compile, guard and test arms of
# scripts/premerge-check.sh (the argument and conflict arms are seeded in
# test_premerge_check_cli.sh).
#
# One hermetic fixture repository: a zero-dependency cargo workspace
# (two library crates and a tiny `xtask` whose `check-guards` fails on a
# seeded marker), the real script copied in beside it, driven offline with
# its own target dir. Every scenario is a base commit and a head commit that
# `git merge-tree` merges CLEANLY — the case the script exists for — and the
# script's verdict is asserted: its exit status and its named message line.
#
#   rename  the case AGENTS.md describes ("The merge bar is the merged tree,
#           not the head"): the head renames `old_name` everywhere it forked with; the base
#           (main) later adds a mention in a region the head's hunks never
#           reach: textually clean, does not compile
#   guard   the head adds a file the fixture's guard refuses
#   test    the head changes a behaviour a test on the base expects
#
# Each seed has a control that exits 0. Assertions use the shared TAP
# harness (scripts/tests/lib/tap.sh).

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

. "$ROOT/scripts/tests/lib/tap.sh"

tap_sandbox relate-premerge-arms-test

if ! command -v cargo >/dev/null 2>&1; then
	tap_skip "premerge-check compile, guard and test arms" "cargo is not on PATH"
	tap_done
	exit
fi
if ! command -v python3 >/dev/null 2>&1; then
	tap_skip "premerge-check compile, guard and test arms" "python3 is not on PATH"
	tap_done
	exit
fi
have_nextest=0
cargo nextest --version >/dev/null 2>&1 && have_nextest=1

repo="$sandbox/repo"
target="$sandbox/target"
mkdir -p "$repo/scripts/lib" "$repo/.cargo" "$repo/relate/fx-a/src" "$repo/relate/fx-b/src" "$repo/testing/xtask/src"
for f in scripts/premerge-check.sh scripts/premerge-test-filter.py scripts/check_cache_save_main_only.py \
	scripts/remediation.py scripts/remediation.sh scripts/lib/usage.sh; do
	cp "$ROOT/$f" "$repo/$f"
done

cat >"$repo/Cargo.toml" <<'TOML'
[workspace]
resolver = "2"
members = ["relate/fx-a", "relate/fx-b", "testing/xtask"]
TOML
printf '[alias]\nxtask = "run --quiet --package xtask --"\n' >"$repo/.cargo/config.toml"
for crate in fx-a fx-b; do
	printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n' "$crate" \
		>"$repo/relate/$crate/Cargo.toml"
done
printf '\n[dependencies]\nfx-a = { path = "../fx-a" }\n' >>"$repo/relate/fx-b/Cargo.toml"
printf '[package]\nname = "xtask"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n' \
	>"$repo/testing/xtask/Cargo.toml"

cat >"$repo/relate/fx-a/src/lib.rs" <<'RS'
pub fn old_name() -> u32 {
    1
}

pub fn stable() -> u32 {
    2
}
RS
printf 'pub mod late;\n\npub fn use_it() -> u32 {\n    fx_a::old_name()\n}\n' >"$repo/relate/fx-b/src/lib.rs"
# The first function is the one the renaming head reaches; the padding keeps
# the base's later additions out of that hunk's context.
{
	printf 'pub fn late() -> u32 {\n    fx_a::old_name()\n}\n'
	i=0
	while [ "$i" -lt 8 ]; do
		printf '\n'
		i=$((i + 1))
	done
} >"$repo/relate/fx-b/src/late.rs"
# The fixture's `check-guards`: exit 1 when a tracked-looking file carries the
# seeded marker (assembled at run time, so this source never carries it).
cat >"$repo/testing/xtask/src/main.rs" <<'RS'
use std::{fs, path::Path, process::ExitCode};

fn scan(dir: &Path, marker: &str, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        let name = path.file_name().expect("name").to_string_lossy().into_owned();
        if name == ".git" || name == "target" {
            continue;
        }
        if path.is_dir() {
            scan(&path, marker, found);
        } else if fs::read_to_string(&path).is_ok_and(|text| text.contains(marker)) {
            found.push(path.display().to_string());
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("check-guards") {
        eprintln!("xtask: unknown verb");
        return ExitCode::from(2);
    }
    let marker = concat!("SEEDED_", "GUARD_", "VIOLATION");
    let mut found = Vec::new();
    scan(Path::new("."), marker, &mut found);
    for path in &found {
        eprintln!("xtask: guard finding: {path} carries the seeded marker");
    }
    if found.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) }
}
RS

git -C "$repo" init -q -b main
git -C "$repo" config user.email t@example.invalid
git -C "$repo" config user.name t
git -C "$repo" config commit.gpgsign false
git -C "$repo" add -- scripts .cargo relate testing Cargo.toml
git -C "$repo" commit -q -m base
fork=$(git -C "$repo" rev-parse HEAD)

# commit_branch <branch> <message>: commit the working tree's edits on a new
# branch off the fork, return to the fork's detached state, print the commit.
start_branch() {
	git -C "$repo" checkout -q -b "$1" "$fork"
}
finish_branch() {
	git -C "$repo" add -- relate testing
	git -C "$repo" commit -q -m "$1"
	git -C "$repo" rev-parse HEAD
}

# Heads (the pull request's side).
start_branch head-rename
sed -i.bak 's/old_name/new_name/' "$repo/relate/fx-a/src/lib.rs" "$repo/relate/fx-b/src/lib.rs"
sed -i.bak '2s/old_name/new_name/' "$repo/relate/fx-b/src/late.rs"
find "$repo/relate" -name '*.bak' -exec rm -f {} +
head_rename=$(finish_branch rename)

start_branch head-guard
printf 'SEEDED_%s\n' GUARD_VIOLATION >"$repo/relate/fx-a/NOTES.txt"
head_guard=$(finish_branch guard)

start_branch head-behaviour
sed -i.bak 's/^    2$/    3/' "$repo/relate/fx-a/src/lib.rs"
find "$repo/relate" -name '*.bak' -exec rm -f {} +
head_behaviour=$(finish_branch behaviour)

start_branch head-noop
printf '\n// a comment\n' >>"$repo/relate/fx-a/src/lib.rs"
head_noop=$(finish_branch noop)

# Bases (main moved on after the fork).
start_branch main-bad
printf 'pub fn newer() -> u32 {\n    fx_a::old_name()\n}\n' >>"$repo/relate/fx-b/src/late.rs"
base_bad=$(finish_branch "main mentions old_name")

start_branch main-ok
printf 'pub fn newer() -> u32 {\n    fx_a::stable()\n}\n' >>"$repo/relate/fx-b/src/late.rs"
base_ok=$(finish_branch "main mentions stable")

start_branch main-test
mkdir -p "$repo/relate/fx-a/tests"
printf '#[test]\nfn stable_is_two() {\n    assert_eq!(fx_a::stable(), 2);\n}\n' >"$repo/relate/fx-a/tests/behaviour.rs"
base_test=$(finish_branch "main adds a behaviour test")

# merges_clean <description> <base> <head>: the case really is textually clean.
merges_clean() {
	git -C "$repo" merge-tree --write-tree "$2" "$3" >/dev/null 2>&1
	tap_check "$1: git merge-tree is clean" $?
}

# verdict <tests 0|1> <base> <head>: run the script; sets $status and $log.
log="$sandbox/run.log"
run_script() {
	tests=$1
	started=$(date +%s)
	# The caller's own PREMERGE_* settings must never reach the fixture run
	# (a PREMERGE_WORKTREE would point it at a real, persistent worktree).
	env -u PREMERGE_WORKTREE -u PREMERGE_KEEP -u PREMERGE_CRATE_TESTS \
		PREMERGE_TESTS="$tests" PREMERGE_TARGET_DIR="$target" CARGO_NET_OFFLINE=true \
		"$repo/scripts/premerge-check.sh" "$3" "$2" >"$log" 2>&1
	status=$?
	elapsed=$(($(date +%s) - started))
}

# expect_needle <present|absent> <needle>: one needle checked against the log
# through the harness's own search (tap_needle_search: the three-valued grep
# status, an unreadable log is its own finding); appends to $bad.
expect_needle() {
	tap_needle_search "$2" "$log"
	case $tap_needle_status:$1 in
	0:present | 1:absent) ;;
	0:absent) bad="$bad unexpected '$2';" ;;
	1:present) bad="$bad missing '$2';" ;;
	*) bad="$bad grep could not read the log for '$2';" ;;
	esac
}

# expect <description> <status> <present needle>... [-- <absent needle>...]:
# the exit status, every needle before `--` in the log, and no needle after
# it.
expect() {
	desc=$1
	want=$2
	shift 2
	bad=
	[ "$status" -eq "$want" ] || bad="status $status, want $want;"
	while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
		expect_needle present "$1"
		shift
	done
	[ "$#" -eq 0 ] || shift
	for needle in "$@"; do
		expect_needle absent "$needle"
	done
	if [ -z "$bad" ]; then
		tap_ok "$desc (${elapsed}s)"
	else
		tap_not_ok "$desc: $bad log:"
		sed 's/^/#   /' "$log"
	fi
}

# COMPILE ARM
merges_clean "rename seed" "$base_bad" "$head_rename"
run_script 0 "$base_bad" "$head_rename"
expect "compile arm: a clean merge whose tree does not compile exits 1" 1 \
	"premerge-check: THE MERGED TREE DOES NOT COMPILE." \
	"premerge-check: merged tree " \
	-- "the merged tree compiles" "repo guards"

merges_clean "rename control" "$base_ok" "$head_rename"
run_script 0 "$base_ok" "$head_rename"
expect "compile arm control: the same rename over a consistent base exits 0" 0 \
	"premerge-check: the merged tree compiles" \
	"premerge-check: the merged tree passes the repo guards" \
	-- "DOES NOT COMPILE"

# GUARD ARM
merges_clean "guard seed" "$base_ok" "$head_guard"
run_script 0 "$base_ok" "$head_guard"
expect "guard arm: a merged tree that compiles and breaks a guard exits 1" 1 \
	"premerge-check: the merged tree compiles" \
	"xtask: guard finding: ./relate/fx-a/NOTES.txt carries the seeded marker" \
	"premerge-check: THE MERGED TREE FAILS A REPO GUARD (see above)." \
	-- "DOES NOT COMPILE" "passes the repo guards"

# TEST ARM
if [ "$have_nextest" -eq 1 ]; then
	merges_clean "test seed" "$base_test" "$head_behaviour"
	run_script 1 "$base_test" "$head_behaviour"
	expect "test arm: a selected test failing on the merged tree exits 1" 1 \
		"premerge-check: the merged tree passes the repo guards" \
		"premerge-check: MERGED-TREE TEST FAILURE (see above)." \
		-- "DOES NOT COMPILE" "TESTS DO NOT COMPILE" "the selected tests pass"

	merges_clean "test control" "$base_test" "$head_noop"
	run_script 1 "$base_test" "$head_noop"
	expect "test arm control: the same test over an unrelated head exits 0" 0 \
		"premerge-check: the selected tests pass on the merged tree" \
		-- "MERGED-TREE TEST FAILURE"
else
	tap_skip "test arm: MERGED-TREE TEST FAILURE" "cargo-nextest is not installed in this environment"
	tap_skip "test arm control: selected tests pass" "cargo-nextest is not installed in this environment"
fi

tap_done
