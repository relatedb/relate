#!/bin/sh
# Seeded-failure proof for the dependency-sources gate (ADR-0989): the
# `cargo deny check sources` run of .github/workflows/cargo-deny.yml (job
# `sources`) must fail on a git dependency under the repository's own
# deny.toml.
#
# - SEEDED: a scratch crate depending on a git source (a bare local
#   repository reached over file://) exits non-zero, reports
#   `sources FAILED`, and names the git source;
# - CONTROL: the same scratch crate with a path-only dependency exits 0 and
#   reports `sources ok`;
# - POLICY: the seeded crate passes under a copy of deny.toml whose
#   `allow-git` names the fixture repository, proving the red comes from the
#   policy and not from the fixture being malformed.
#
# Hermetic: no network, no registry, no advisory database (`check sources`
# reads only the lock; the fixture's one git fetch is file://, into a
# sandbox CARGO_HOME). The workflow's separate tracked-cargo-config step is
# an inline script and is not exercised here.
# Needs cargo, cargo-deny and git; without them the suite skips loudly, and
# RELATE_REQUIRE_TOOLS=1 (set by the cargo-deny workflow, which installs the
# pinned cargo-deny) turns a missing tool into a failure.
# Output and exit contract: scripts/tests/lib/tap.sh.

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

. "$ROOT/scripts/tests/lib/tap.sh"

missing=
for tool in cargo cargo-deny git; do
	command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"
done
if [ -n "$missing" ]; then
	reason="not on PATH:$missing"
	if [ "${RELATE_REQUIRE_TOOLS:-}" = 1 ]; then
		tap_not_ok "cargo-deny sources seeded failure: $reason (RELATE_REQUIRE_TOOLS=1)"
	else
		echo "SKIPPING cargo-deny sources seeded failure: $reason. The cargo-deny workflow installs the pinned cargo-deny and sets RELATE_REQUIRE_TOOLS=1, where absence fails." >&2
		tap_skip "cargo-deny sources seeded failure" "$reason"
	fi
	tap_done
	exit $?
fi

tap_sandbox cargo-deny-sources

# Sandbox cargo home, file:// allowed (lock generation needs no network);
# nothing outside the sandbox
# is read or written. The fixture repository is created in place.
CARGO_HOME="$sandbox/cargo-home"
GIT_ALLOW_PROTOCOL=file
GIT_CONFIG_GLOBAL=/dev/null
GIT_CONFIG_SYSTEM=/dev/null
export CARGO_HOME GIT_ALLOW_PROTOCOL GIT_CONFIG_GLOBAL GIT_CONFIG_SYSTEM

dep="$sandbox/dep"
mkdir -p "$dep/src"
printf '[package]\nname = "seeded-git-dep"\nversion = "0.1.0"\nedition = "2021"\n' >"$dep/Cargo.toml"
echo 'pub fn seeded() {}' >"$dep/src/lib.rs"
git -C "$dep" init -q . &&
	git -C "$dep" add . &&
	git -C "$dep" -c user.name=fixture -c user.email=fixture@example.invalid commit -q -m fixture
tap_check "fixture: the git dependency repository is created" $?
dep_url="file://$dep"

# $1 = crate dir name, $2 = the dependency line
make_crate() {
	mkdir -p "$sandbox/$1/src"
	printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n%s\n' "$1" "$2" >"$sandbox/$1/Cargo.toml"
	echo 'fn main() {}' >"$sandbox/$1/src/main.rs"
	(cd "$sandbox/$1" && cargo generate-lockfile) >"$sandbox/$1.lock.log" 2>&1
}

# The workflow's invocation (`cargo deny --config deny.toml --manifest-path
# <crate>/Cargo.toml check sources`); $1 = crate dir name, $2 = config,
# $3 = label for the capture files.
run_sources() {
	tap_run_capture "$sandbox/$3.out" "$sandbox/$3.err" -- \
		cargo deny --config "$2" --manifest-path "$sandbox/$1/Cargo.toml" check sources
}

has() { # $1 = description, $2 = fixed string, $3 = label
	grep -F -q -- "$2" "$sandbox/$3.out" "$sandbox/$3.err"
	tap_check "$1" $?
}

# SEEDED
make_crate seeded "seeded-git-dep = { git = \"$dep_url\" }"
tap_check "seeded: the lock is generated" $?
grep -F -q "git+$dep_url" "$sandbox/seeded/Cargo.lock"
tap_check "seeded: the lock records the git source" $?
run_sources seeded "$ROOT/deny.toml" seeded
[ "$tap_status" -ne 0 ]
tap_check "seeded: cargo deny check sources exits non-zero (status $tap_status)" $?
has "seeded: the report says sources FAILED" 'sources FAILED' seeded
has "seeded: the report names the git source" "git+$dep_url" seeded

# CONTROL
make_crate control "seeded-git-dep = { path = \"../dep\" }"
tap_check "control: the lock is generated" $?
run_sources control "$ROOT/deny.toml" control
tap_check "control: a path-only dependency exits 0 (status $tap_status)" "$tap_status"
has "control: the report says sources ok" 'sources ok' control

# POLICY
sed "s|^allow-git = .*|allow-git = [\"$dep_url\"]|" "$ROOT/deny.toml" >"$sandbox/allow.toml"
grep -F -q "allow-git = [\"$dep_url\"]" "$sandbox/allow.toml"
tap_check "policy: the allow-git copy of deny.toml is built" $?
run_sources seeded "$sandbox/allow.toml" policy
tap_check "policy: the seeded crate passes when its source is allowed (status $tap_status)" "$tap_status"

tap_done
