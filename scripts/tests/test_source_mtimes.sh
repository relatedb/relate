#!/usr/bin/env bash
# scripts/source-mtimes.sh on a throwaway cargo workspace (core <- app, plus an
# unrelated crate). The audit that the mechanism cannot give a false green:
#  - after a "fresh checkout" (every file stamped now) at a later commit, only
#    the crates whose sources changed rebuild, the unrelated one does not;
#  - the changed crate's NEW code is what runs: a test that only passes
#    against the new behavior passes (a skipped rebuild would fail it);
#  - with no marker everything rebuilds, as without the script;
#  - record keeps an existing marker, and apply names the unreadable commit
#    fallback.
# Needs cargo and git; offline, no dependencies.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="$(cd "$here/.." && pwd)/source-mtimes.sh"
command -v cargo >/dev/null 2>&1 || { echo "SKIPPING test_source_mtimes: cargo not installed" >&2; exit 0; }

pass=0; fail=0
check() { if [[ "$2" == "$3" ]]; then pass=$((pass+1)); else fail=$((fail+1)); echo "not ok - $1 (want $3, got $2)"; fi; }
has() { if grep -q "$2" <<<"$3"; then pass=$((pass+1)); else fail=$((fail+1)); echo "not ok - $1 (missing: $2)"; fi; }
hasnt() { if grep -q "$2" <<<"$3"; then fail=$((fail+1)); echo "not ok - $1 (found: $2)"; else pass=$((pass+1)); fi; }

work="$(mktemp -d)"; trap 'rm -rf -- "$work"' EXIT
cd "$work"
git init -q -b main . && git config user.email t@example.invalid && git config user.name t
mkdir -p core/src app/src other/src
printf '[workspace]\nmembers=["core","app","other"]\nresolver="2"\n' > Cargo.toml
printf '[package]\nname="core"\nversion="0.1.0"\nedition="2021"\n' > core/Cargo.toml
printf '[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n[dependencies]\ncore={path="../core"}\n' > app/Cargo.toml
printf '[package]\nname="other"\nversion="0.1.0"\nedition="2021"\n' > other/Cargo.toml
echo 'pub fn answer() -> u32 { 1 }' > core/src/lib.rs
printf 'pub fn v() -> u32 { core::answer() }\n#[cfg(test)] mod t { #[test] fn it() { assert_eq!(super::v(), 1); } }\n' > app/src/lib.rs
echo 'pub fn z() -> u32 { 0 }' > other/src/lib.rs
printf 'target/\n' > .gitignore
git add -A && git commit -q -m a
export CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0

cargo test --offline --no-run >/dev/null 2>&1 || { echo "not ok - the fixture does not build"; exit 1; }
marker="$work/marker/.source-sha"
"$script" record "$marker" >/dev/null; check "record writes the marker" "$(cat "$marker")" "$(git rev-parse HEAD)"
git commit -q --allow-empty -m noise
"$script" record "$marker" >/dev/null; check "record keeps an existing marker" "$(cat "$marker")" "$(git rev-parse HEAD~1)"

# Commit B: core's behavior changes and a test that only the new code can pass
# is added to core, and app's test follows the new behavior.
printf 'pub fn answer() -> u32 { 2 }\n#[cfg(test)] mod t { #[test] fn the_new_answer() { assert_eq!(super::answer(), 2); } }\n' > core/src/lib.rs
sed -i.bak 's/, 1)/, 2)/' app/src/lib.rs && rm -f app/src/lib.rs.bak
git add -A && git commit -q -m b
sleep 1; git ls-files -z | xargs -0 touch      # a fresh checkout: every file is "now"
"$script" apply "$marker" >/dev/null
out="$(cargo test --offline 2>&1)"; status=$?
check "the tests pass" "$status" 0
has "the test only the NEW source contains ran (a stale binary lacks it)" "the_new_answer ... ok" "$out"
has "the dependent's updated test ran too" "it ... ok" "$out"
has "core rebuilds" "Compiling core" "$out"
has "app (dependent) rebuilds" "Compiling app" "$out"
hasnt "the unrelated crate does not rebuild" "Compiling other" "$out"

# No marker: the checkout's mtimes stand, so everything rebuilds.
sleep 1; git ls-files -z | xargs -0 touch
has "no marker is announced" "no marker" "$("$script" apply "$work/absent/.source-sha" 2>&1)"
mkdir -p "$work/refmark"; echo "HEAD" > "$work/refmark/.source-sha"
has "a ref name as the marker is refused" "not a commit id" "$("$script" apply "$work/refmark/.source-sha" 2>&1)"
out="$(cargo test --offline 2>&1)"
has "no marker rebuilds the unrelated crate too" "Compiling other" "$out"

# A marker naming an unreadable commit is the same fallback.
mkdir -p "$work/bad"; echo "0123456789012345678901234567890123456789" > "$work/bad/.source-sha"
out="$("$script" apply "$work/bad/.source-sha" 2>&1)"
has "an unreadable commit falls back" "not readable" "$out"

echo "# pass $pass, fail $fail"
[[ $fail -eq 0 ]]
