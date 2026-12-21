#!/usr/bin/env bash
# Make a fresh checkout's source mtimes agree with a restored build cache, so
# cargo recompiles exactly the crates whose sources changed since the cache's
# build, instead of every workspace crate.
#
# Why: cargo treats a crate as stale when a source file is NEWER than the
# artifact. A fresh checkout stamps every file "now", so every restored
# workspace crate is rebuilt although nothing in it changed.
#
# Usage:
#   scripts/source-mtimes.sh apply  <marker-file>   before the build
#   scripts/source-mtimes.sh record <marker-file>   after a successful build
#
# The marker holds the commit the cache's artifacts were built from.
#
# apply: with a marker naming a commit whose tree can be read, every tracked
# file gets an old fixed mtime and exactly the files that differ between that
# commit and HEAD (`git diff --name-only`), plus any untracked file, are
# touched to now. A file differs from what the artifacts were built from if
# and only if it is touched, so no rebuild is skipped that a fresh checkout
# would have done. With no marker, or a commit that cannot be read, nothing is
# changed: the checkout's own mtimes stand and everything rebuilds, as before.
#
# record: writes HEAD to the marker ONLY when none exists. A job that restored
# a cache and rebuilt a subset of its crates must not advance the marker (the
# crates it did not rebuild still hold the older commit's artifacts); the
# marker moves only when the target was built from nothing.
#
# Environment: SOURCE_MTIMES_EPOCH_TOUCH (the old mtime, touch -t form, default
# 200001010000).
set -euo pipefail

mode="${1:-}"
marker="${2:-}"
[[ ( "$mode" == apply || "$mode" == record ) && -n "$marker" ]] || {
  echo "usage: source-mtimes.sh apply|record <marker-file>" >&2
  exit 2
}
old="${SOURCE_MTIMES_EPOCH_TOUCH:-200001010000}"

case "$mode" in
  record)
    if [[ -f "$marker" ]]; then
      echo "source-mtimes: marker kept ($(cat "$marker")); this build started from a restored cache"
      exit 0
    fi
    mkdir -p "$(dirname "$marker")"
    git rev-parse HEAD > "$marker"
    echo "source-mtimes: marker recorded ($(cat "$marker"))"
    ;;
  apply)
    if [[ ! -s "$marker" ]]; then
      echo "source-mtimes: no marker; the checkout's mtimes stand (full workspace rebuild)"
      exit 0
    fi
    built_from="$(tr -d '[:space:]' < "$marker")"
    # The marker is restored cache state: only a full commit id counts, never a
    # ref name (a ref would make the diff empty and skip every rebuild).
    if [[ ! "$built_from" =~ ^[0-9a-f]{40}$ ]]; then
      echo "source-mtimes: marker is not a commit id; the checkout's mtimes stand (full workspace rebuild)"
      exit 0
    fi
    if ! git cat-file -e "${built_from}^{commit}" 2>/dev/null; then
      # A shallow checkout lacks the commit; its tree alone is enough for the diff.
      git fetch --quiet --no-tags --depth=1 origin "$built_from" 2>/dev/null || true
    fi
    if ! git cat-file -e "${built_from}^{commit}" 2>/dev/null; then
      echo "source-mtimes: cache commit ${built_from} not readable; the checkout's mtimes stand (full workspace rebuild)"
      exit 0
    fi
    changed="$(mktemp)"
    trap 'rm -f -- "$changed"' EXIT
    { git diff --name-only -z "$built_from" HEAD; git ls-files --others --exclude-standard -z; } > "$changed"
    git ls-files -z | xargs -0 touch -t "$old"
    # Deleted paths no longer exist; everything else that differs is touched to now.
    xargs -0 -I{} sh -c '[ -e "$1" ] && touch "$1" || true' _ {} < "$changed"
    echo "source-mtimes: cache built from ${built_from}; $(tr -cd '\0' < "$changed" | wc -c | tr -d ' ') path(s) differ and keep fresh mtimes, the rest are fresh against the artifacts"
    ;;
esac
