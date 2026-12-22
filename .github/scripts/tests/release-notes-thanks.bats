# Behavioral tests for release-notes-thanks.sh
#
# Locks the reporter thank-you contract: outside reporters whose issues
# closed as completed inside the tag window are credited by handle and
# issue number; excluded logins, bots, not-planned closes and out-of-window
# closes are not; titles never reach the block; an empty result writes
# an empty file; a gh failure fails closed.
#
# Local run:
#   bats .github/scripts/tests/release-notes-thanks.bats

bats_require_minimum_version 1.5.0

load gh-stub

TESTS_DIR="$(cd "$(dirname "$BATS_TEST_FILENAME")" && pwd)"
SCRIPT="${TESTS_DIR}/../release-notes-thanks.sh"

setup() {
  TEST_TMP="$(mktemp -d)"
  export TEST_TMP
  STUBS_DIR="${TEST_TMP}/stubs"
  mkdir -p "${STUBS_DIR}"
  (
    cd "${TEST_TMP}"
    git init -q repo
    cd repo
    git config user.email "thanks@test"
    git config user.name "thanks test"
    GIT_COMMITTER_DATE="2026-01-10T12:00:00Z" git commit -q --allow-empty -m "chore: initial" --date "2026-01-10T12:00:00Z"
    git tag -a v0.1.0 -m "v0.1.0"
    GIT_COMMITTER_DATE="2026-02-10T12:00:00Z" git commit -q --allow-empty -m "feat: thing" --date "2026-02-10T12:00:00Z"
    git tag -a v0.2.0 -m "v0.2.0"
  )
  printf '# comment\n\nmaint\n' > "${TEST_TMP}/exclude.txt"
  export EXCLUDE_FILE="${TEST_TMP}/exclude.txt"
  export GH_STUB_LOG="${TEST_TMP}/gh.log"
  : > "${GH_STUB_LOG}"
  export GH_STUB_ISSUES="${TEST_TMP}/issues.json"
  write_gh_stub "${STUBS_DIR}/gh" <<'ARMS'
  "issue list")
    cat "${GH_STUB_ISSUES:?GH_STUB_ISSUES not set}"
    ;;
ARMS
  export PATH="${STUBS_DIR}:${PATH}"
  cd "${TEST_TMP}/repo"
}

teardown() {
  rm -rf "${TEST_TMP}"
}

issue() { # number login closedAt stateReason
  printf '{"number":%s,"author":{"login":"%s"},"closedAt":"%s","stateReason":"%s"}' "$1" "$2" "$3" "$4"
}

@test "credits outside reporters by handle and number, most issues first" {
  {
    printf '['
    issue 11 alice 2026-01-20T00:00:00Z COMPLETED; printf ','
    issue 12 bob 2026-01-21T00:00:00Z COMPLETED; printf ','
    issue 13 alice 2026-02-01T00:00:00Z COMPLETED
    printf ']'
  } > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  grep -q '^## Thank you to our reporters$' "${TEST_TMP}/thanks.md"
  grep -q '^3 issues reported by 2 people were fixed' "${TEST_TMP}/thanks.md"
  [ "$(grep '^- @' "${TEST_TMP}/thanks.md" | head -1)" = "- @alice: #11, #13" ]
  grep -q '^- @bob: #12$' "${TEST_TMP}/thanks.md"
}

@test "singular wording for one issue from one person" {
  printf '[%s]' "$(issue 11 alice 2026-01-20T00:00:00Z COMPLETED)" > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  grep -q '^1 issue reported by 1 person was fixed' "${TEST_TMP}/thanks.md"
}

@test "excluded logins, bots, not-planned and out-of-window closes are not credited" {
  {
    printf '['
    issue 21 maint 2026-01-20T00:00:00Z COMPLETED; printf ','
    issue 22 dependabot[bot] 2026-01-20T00:00:00Z COMPLETED; printf ','
    issue 23 carol 2026-01-20T00:00:00Z NOT_PLANNED; printf ','
    issue 24 dave 2026-01-05T00:00:00Z COMPLETED; printf ','
    issue 25 erin 2026-03-01T00:00:00Z COMPLETED; printf ','
    issue 26 frank 2026-01-22T00:00:00Z COMPLETED
    printf ']'
  } > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  grep -q '^- @frank: #26$' "${TEST_TMP}/thanks.md"
  ! grep -qE 'maint|dependabot|carol|dave|erin' "${TEST_TMP}/thanks.md"
}

@test "a malformed login is dropped, never emitted" {
  {
    printf '['
    issue 31 'x](http://evil)' 2026-01-20T00:00:00Z COMPLETED; printf ','
    issue 32 gina 2026-01-20T00:00:00Z COMPLETED
    printf ']'
  } > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  ! grep -q 'evil' "${TEST_TMP}/thanks.md"
  grep -q '^- @gina: #32$' "${TEST_TMP}/thanks.md"
}

@test "an empty range writes an empty file and succeeds" {
  printf '[]' > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  [ -f "${TEST_TMP}/thanks.md" ]
  [ ! -s "${TEST_TMP}/thanks.md" ]
}

@test "the first release counts every closed issue up to the tag" {
  printf '[%s]' "$(issue 41 hank 2026-01-05T00:00:00Z COMPLETED)" > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" "" v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  grep -q '^- @hank: #41$' "${TEST_TMP}/thanks.md"
}

@test "a gh failure fails closed" {
  printf '[]' > "${GH_STUB_ISSUES}"
  GH_STUB_FAIL=list run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -ne 0 ]
}

@test "a missing exclusion file fails closed" {
  printf '[]' > "${GH_STUB_ISSUES}"
  EXCLUDE_FILE="${TEST_TMP}/nope.txt" run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -ne 0 ]
}

@test "a tag dated in another UTC offset bounds the window by the instant" {
  # v0.3.0's commit is 2026-03-10T12:00+05:00 = 07:00Z. An issue closed at
  # 09:00Z is AFTER the tag; compared as strings it would sort before it.
  GIT_COMMITTER_DATE="2026-03-10T12:00:00+05:00" git commit -q --allow-empty -m "feat: later" --date "2026-03-10T12:00:00+05:00"
  git tag -a v0.3.0 -m "v0.3.0"
  {
    printf '['
    issue 51 ivy 2026-03-10T09:00:00Z COMPLETED; printf ','
    issue 53 jon 2026-03-10T06:00:00Z COMPLETED
    printf ']'
  } > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.2.0 v0.3.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  grep -q '^- @jon: #53$' "${TEST_TMP}/thanks.md"
  ! grep -q ivy "${TEST_TMP}/thanks.md"
}

@test "the exclusion list matches case-insensitively" {
  printf 'Maint\n' > "${TEST_TMP}/exclude.txt"
  printf '[%s]' "$(issue 52 MAINT 2026-01-20T00:00:00Z COMPLETED)" > "${GH_STUB_ISSUES}"
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -eq 0 ]
  [ ! -s "${TEST_TMP}/thanks.md" ]
}

@test "a listing that fills the page cap fails closed" {
  python3 - "${GH_STUB_ISSUES}" <<'PY'
import json, sys
rows = [{"number": n, "author": {"login": "zed"}, "closedAt": "2026-01-20T00:00:00Z", "stateReason": "COMPLETED"} for n in range(1, 1001)]
json.dump(rows, open(sys.argv[1], "w"))
PY
  run "${SCRIPT}" v0.1.0 v0.2.0 "${TEST_TMP}/thanks.md"
  [ "$status" -ne 0 ]
}
