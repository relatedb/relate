#!/bin/sh
# Seeded-failure proof for the workspace lint policy (ADR-0963): the
# `[workspace.lints.*]` tables of the root Cargo.toml, applied to a scratch
# crate, must turn `cargo clippy -- -D warnings` red on
#
# - a `todo!()` in production code (`clippy::todo`), and
# - an `#[expect(...)]` whose lint no longer fires (the waiver that rots);
#
# and stay green on a clean control. The fixture sources are checked in under
# scripts/tests/fixtures/lint-seeds/ (as lib.rs.fixture: a seeded #[expect]
# in a .rs file would count against the waiver baseline); the policy is read
# from the real root Cargo.toml at run time (the scratch workspace carries a
# copy of exactly its `[workspace.lints.*]` tables), so weakening the policy
# there fails here, and no engine crate is edited. Hermetic: no dependencies,
# no network.
# Needs cargo with clippy; without it the suite skips loudly, and
# RELATE_REQUIRE_TOOLS=1 turns that into a failure. Output and exit
# contract: scripts/tests/lib/tap.sh.

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
FIX="$ROOT/scripts/tests/fixtures/lint-seeds"

. "$ROOT/scripts/tests/lib/tap.sh"

if ! (cd "$ROOT" && cargo clippy --version) >/dev/null 2>&1; then
	reason="cargo clippy is not available"
	if [ "${RELATE_REQUIRE_TOOLS:-}" = 1 ]; then
		tap_not_ok "workspace lint seeded failures: $reason (RELATE_REQUIRE_TOOLS=1)"
	else
		echo "SKIPPING workspace lint seeded failures: $reason. CI sets RELATE_REQUIRE_TOOLS=1, where absence fails." >&2
		tap_skip "workspace lint seeded failures" "$reason"
	fi
	tap_done
	exit $?
fi

tap_sandbox workspace-lints-seeded

# The policy: every `[workspace.lints...]` table of the root manifest, verbatim.
awk '/^\[/ { on = ($0 ~ /^\[workspace\.lints(\.|\])/) } on' "$ROOT/Cargo.toml" >"$sandbox/policy.toml"
grep -q '^todo = "deny"' "$sandbox/policy.toml"
tap_check "policy: the root Cargo.toml's workspace lint tables are extracted (todo is denied)" $?

make_crate() { # $1 = fixture name; a one-member workspace over it
	mkdir -p "$sandbox/$1/member/src"
	{
		printf '[workspace]\nmembers = ["member"]\nresolver = "2"\n\n'
		cat "$sandbox/policy.toml"
	} >"$sandbox/$1/Cargo.toml"
	printf '[package]\nname = "member"\nversion = "0.1.0"\nedition = "2021"\n[lints]\nworkspace = true\n' >"$sandbox/$1/member/Cargo.toml"
	cp "$FIX/$1/lib.rs.fixture" "$sandbox/$1/member/src/lib.rs"
}

run_clippy() { # $1 = fixture name
	tap_run_capture "$sandbox/$1.out" "$sandbox/$1.err" -- \
		env CARGO_TARGET_DIR="$sandbox/target" \
		cargo clippy --manifest-path "$sandbox/$1/Cargo.toml" --all-targets -- -D warnings
}

for name in todo stale-expect clean; do make_crate "$name"; done

run_clippy todo
tap_check_refusal "seeded todo!(): clippy exits non-zero (status $tap_status)" "$tap_status"
assert_present "seeded todo!(): the report names the lint" '`todo` should not be present in production code' "$sandbox/todo.out" "$sandbox/todo.err"

run_clippy stale-expect
tap_check_refusal "seeded stale #[expect]: clippy exits non-zero (status $tap_status)" "$tap_status"
assert_present "seeded stale #[expect]: the report says the expectation is unfulfilled" 'this lint expectation is unfulfilled' "$sandbox/stale-expect.out" "$sandbox/stale-expect.err"

run_clippy clean
tap_check "control: the clean crate passes the same policy (status $tap_status)" "$tap_status"

tap_done
