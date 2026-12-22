#!/usr/bin/env python3
"""Run lychee over the docs and judge its report: a timeout is a warning, a
broken link is a failure.

lychee exits 2 for any failed link, a timeout included. A timeout says the
host did not answer inside `timeout` (lychee.toml), which is a statement
about that host and the runner's network on that day, never about the page
the link points at: a site that answers 200 from outside CI still timed out
on main and on a PR. A 404, a DNS failure or a refused connection is a
statement about the link, and still fails.

    python3 scripts/check_links.py --config lychee.toml --no-progress \\
        --root-dir "$(pwd)/docs" README.md docs/guides docs/reference

Every argument goes to lychee; this script adds `--format json` and reads
the report. `LYCHEE_BIN` names the binary (default `lychee`). Exit 0: no
failed link, or timeouts only (each printed as a `::warning::`). Exit 1: a
link failed for another reason, or lychee did not produce a readable report.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from remediation import emit  # noqa: E402

GATE = "link check"
RULE = (
    "a documentation link that no longer resolves ships a broken page; a link "
    "whose host merely did not answer in time says nothing about the page, so "
    "only the first fails the build"
)
FIX = (
    "open each failed URL below: a 404 or a moved page means update or remove "
    "the link in the file named; a DNS or connection failure means the host is "
    "gone, remove the link; a one-off failure of a host that blocks CI "
    "runners is excluded in lychee.toml with a comment naming the evidence"
)
ESCALATE = (
    "a host times out on every run for days (the warnings repeat): the link is "
    "effectively dead for readers too, so remove it or ask the maintainers "
    "whether to exclude it; never raise `timeout` or `max_retries` to pass"
)

LYCHEE_USAGE_EXIT = 1
LYCHEE_LINK_FAILURES_EXIT = 2


def failures_of(report: dict) -> tuple[list[tuple[str, str, str]], list[tuple[str, str]]]:
    """`(failures, timeouts)`: each failure is `(file, url, why)`, each timeout `(file, url)`."""
    failures: list[tuple[str, str, str]] = []
    timeouts: list[tuple[str, str]] = []
    for source, entries in (report.get("error_map") or {}).items():
        for entry in entries:
            status = entry.get("status") or {}
            if status.get("text") == "Timeout":
                timeouts.append((source, entry["url"]))
            else:
                why = status.get("text", "failed")
                if "code" in status:
                    why = f"{why} ({status['code']})"
                failures.append((source, entry["url"], why))
    return failures, timeouts


def verdict(exit_code: int, report: dict | None) -> tuple[bool, list[str]]:
    """`(ok, lines)`: whether the check passes and what to print."""
    if exit_code == 0:
        return True, []
    if exit_code != LYCHEE_LINK_FAILURES_EXIT or report is None:
        return False, [f"lychee exited {exit_code} without a readable link report"]
    failures, timeouts = failures_of(report)
    lines = [f"::warning::{url} timed out (listed in {source}); not a failure" for source, url in timeouts]
    # The counters and the map must agree: a failed link the map does not
    # show is an unreadable report, never a pass.
    counted = (report.get("errors", 0) or 0) + (report.get("unknown", 0) or 0)
    if counted != len(failures):
        return False, lines + [
            f"the report counts {counted} failed links but lists {len(failures)}: not trusting it"
        ]
    if failures:
        return False, lines + [f"{source}: {url} -> {why}" for source, url, why in failures]
    return True, lines


def main(argv: list[str]) -> int:
    binary = os.environ.get("LYCHEE_BIN", "lychee")
    run = subprocess.run(
        [binary, *argv, "--format", "json"],
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    report: dict | None
    try:
        report = json.loads(run.stdout) if run.stdout.strip() else None
    except json.JSONDecodeError:
        report = None
    ok, lines = verdict(run.returncode, report)
    for line in lines:
        print(line, file=sys.stdout if ok else sys.stderr)
    if report is not None:
        print(
            "link check: {total} links, {successful} ok, {timeouts} timed out (warnings), "
            "{errors} failed".format(
                total=report.get("total", "?"),
                successful=report.get("successful", "?"),
                timeouts=report.get("timeouts", "?"),
                errors=report.get("errors", "?"),
            )
        )
    if not ok:
        emit(GATE, RULE, FIX, ESCALATE)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
