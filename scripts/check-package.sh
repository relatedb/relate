#!/usr/bin/env bash
# The publish-closure gate (ADR-0665, ADR-0968): package every crate the
# release publishes, exactly as `cargo publish` would assemble them, without
# publishing.
#
# The publish set is not spelled here: scripts/crates_publish_order.py is the
# one owner of "which crates", so a crate added to or removed from the
# release changes this gate with it. Only the set is taken from it: one cargo
# invocation resolves the members together, so publish order is not checked.
#
# Usage: scripts/check-package.sh [--verify]
#   (default)  `cargo package --no-verify`: assemble each archive and validate
#              its manifest; compiles nothing. Catches a manifest cargo cannot
#              package (unversioned or path-only dependency, excluded file).
#              Per-PR budget: a few seconds warm.
#   --verify   also unpack each archive and build it from the .crate, so a
#              crate that packages but does not build (missing include files,
#              build.rs inputs, feature combinations the archive drops) fails
#              here. Compiles the closure: minutes, not seconds; the dry-run's
#              heavier tier runs it.
# Env:   none. Needs cargo and python3 on PATH.
#
# Before a release cut the internal path-dep versions are ahead of the
# registry; one invocation over the whole set resolves them together, so the
# skew does not trip this gate. A dependency that is genuinely unversioned
# reads `dependency \`<name>\` does not specify a version`.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

verify=false
case "${1:-}" in
"") ;;
--verify) verify=true ;;
*)
	echo "usage: scripts/check-package.sh [--verify]" >&2
	exit 2
	;;
esac

# Captured by command substitution so a failing crates_publish_order.py
# stops the script (a process substitution would hide its exit status).
order=$(python3 scripts/crates_publish_order.py)
if [ -z "$order" ]; then
	echo "check-package: crates_publish_order.py named no crates" >&2
	exit 1
fi

names=()
while IFS= read -r crate; do
	names+=("$crate")
done <<<"$order"

flags=()
for crate in "${names[@]}"; do
	flags+=(-p "$crate")
done

if [ "$verify" = true ]; then
	echo "check-package: packaging ${#names[@]} crates, building each from its archive" >&2
	cargo package "${flags[@]}"
else
	echo "check-package: packaging ${#names[@]} crates (--no-verify)" >&2
	cargo package "${flags[@]}" --no-verify
fi
