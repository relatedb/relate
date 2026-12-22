#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C.UTF-8

# ============================================================
# release-notes-thanks.sh
#
# Build the reporter thank-you block for a release's notes
# (ADR-0618 amendment, see the ADR that adds this script): the
# people whose GitHub issues were resolved in the tag range, by
# handle and issue number. The repository takes no outside pull
# requests, so a report is the contribution, and the notes credit it.
#
# "Resolved in the range" = an issue closed as completed between the
# previous tag's commit date and this tag's. It is deliberately NOT
# keyed on closing keywords: most fixes here close an issue without a
# `Fixes #N` link, so a closing-reference harvest would miss nearly
# every external report.
#
# Runs in the TRUSTED zone (gh access) and is fully deterministic: no
# model writes the block. Only the login and the issue number — values
# validated against strict patterns — reach the output; issue titles
# and bodies, which are untrusted text, never do.
#
# Excluded: bots (`app/…`, `…[bot]`) and the logins listed in
# .github/release-notes-thanks-exclude.txt.
#
# Output: OUTPUT_FILE holds the markdown block, or is empty when the
# range resolved no outside report (the caller then appends nothing).
#
# Usage: release-notes-thanks.sh PREV_TAG RELEASE_TAG OUTPUT_FILE
#   PREV_TAG    previous release tag; empty for the first release
#               (every closed issue up to RELEASE_TAG counts)
#   RELEASE_TAG the release tag, e.g. v1.8.0
#   OUTPUT_FILE e.g. target/release-notes/thanks.md
#
# Env: GH_TOKEN (read-only issue listing); EXCLUDE_FILE overrides
# the exclusion list path (tests).
# ============================================================

die() { echo "::error::release-notes-thanks: $*" >&2; exit 1; }

[ "$#" -eq 3 ] || die "usage: release-notes-thanks.sh PREV_TAG RELEASE_TAG OUTPUT_FILE"

PREV_TAG="$1"
RELEASE_TAG="$2"
OUTPUT_FILE="$3"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXCLUDE_FILE="${EXCLUDE_FILE:-${HERE}/../release-notes-thanks-exclude.txt}"

for tool in git gh jq; do
  command -v "$tool" >/dev/null 2>&1 || die "'$tool' is not on PATH"
done
[ -f "$EXCLUDE_FILE" ] || die "exclusion file '${EXCLUDE_FILE}' is missing"

# The window is compared in epoch seconds: `%cI` carries each commit's own
# UTC offset, and ISO strings in different offsets do not sort by time.
END="$(git log -1 --format=%ct "${RELEASE_TAG}")"
if [ -n "${PREV_TAG}" ]; then
  START="$(git log -1 --format=%ct "${PREV_TAG}")"
else
  START=0
fi
LIMIT=1000

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Excluded logins as a JSON array (comments and blanks dropped).
grep -vE '^[[:space:]]*(#|$)' "$EXCLUDE_FILE" \
  | jq -R . | jq -s . > "${WORK}/exclude.json"

# `closed:>=` narrows server-side, one day wider than the window so a
# timezone edge never trims it; the jq window below is the exact bound.
# A gh failure — or a result that fills the page cap, which may have cut
# the window — fails the run: never a silently thin block.
SINCE_DAY="$(jq -nr --argjson s "$START" '($s - 86400) | strftime("%Y-%m-%d")')"
gh issue list --state closed --limit "$LIMIT" \
    --search "closed:>=${SINCE_DAY}" \
    --json number,author,closedAt,stateReason > "${WORK}/issues.json" \
  || die "gh issue list failed — refusing to emit a partial credit block"
[ "$(jq 'length' "${WORK}/issues.json")" -lt "$LIMIT" ] \
  || die "the issue listing filled its ${LIMIT}-issue cap — the window may be cut; refusing to emit a partial credit block"

# Selection, in order: completed closes inside the window; a login that
# fits GitHub's handle grammar (this alone drops every bot — `app/…` and
# `…[bot]` carry characters the grammar refuses — and anything that could
# carry markup); a login not on the exclusion list, compared
# case-insensitively because GitHub logins are.
jq -r --argjson start "$START" --argjson end "$END" --slurpfile m "${WORK}/exclude.json" '
  ($m[0] | map(ascii_downcase)) as $excluded
  | [ .[]
    | select(.stateReason == "COMPLETED")
    | select((.closedAt | fromdateiso8601) as $t | $t > $start and $t <= $end)
    | select(.author.login != null)
    | select(.author.login | test("^[A-Za-z0-9]([A-Za-z0-9-]{0,38})$"))
    | select((.author.login | ascii_downcase) as $l | $excluded | index($l) | not)
  ]
  | group_by(.author.login)
  | map({login: .[0].author.login, numbers: ([.[].number] | sort)})
  | sort_by([-(.numbers | length), (.login | ascii_downcase)])
' "${WORK}/issues.json" > "${WORK}/groups.json"

people="$(jq 'length' "${WORK}/groups.json")"
mkdir -p "$(dirname "${OUTPUT_FILE}")"
if [ "$people" -eq 0 ]; then
  : > "${OUTPUT_FILE}"
  echo "[release-notes] thanks: no outside report resolved up to ${RELEASE_TAG}"
  exit 0
fi

issues="$(jq '[.[].numbers | length] | add' "${WORK}/groups.json")"
# pick N ONE MANY: the singular word when N is 1, else the plural.
pick() { if [ "$1" -eq 1 ]; then echo "$2"; else echo "$3"; fi; }
{
  printf '## Thank you to our reporters\n\n'
  printf '%s %s reported by %s %s %s fixed in this release. This project takes no outside pull requests, so a good report is the contribution; thank you.\n\n' \
    "$issues" "$(pick "$issues" issue issues)" \
    "$people" "$(pick "$people" person people)" \
    "$(pick "$issues" was were)"
  jq -r '.[] | "- @\(.login): " + ([.numbers[] | "#\(.)"] | join(", "))' "${WORK}/groups.json"
} > "${OUTPUT_FILE}"
echo "[release-notes] thanks: ${issues} issue(s) from ${people} reporter(s)"
