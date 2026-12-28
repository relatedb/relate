#!/usr/bin/env python3
"""Whether this hourly full-matrix run has anything new to test (ADR-1029).

The hourly `ci.yml` run on `main` exits early when `HEAD` equals the commit of
the last scheduled run that reached a verdict (success or failure; a cancelled
run proved nothing). A red result on that commit already alerted, and the
same tree would only repeat it.

Usage: ci_hourly_noop.py --repo OWNER/NAME --sha SHA      (needs `gh` + GH_TOKEN)
Prints `noop=true` or `noop=false` (the $GITHUB_OUTPUT line) and exits 0. The
read is tried READ_TRIES times with a growing pause; if it still fails the
answer is an explicit `noop=false` (a run never skips on a guess: the safe
direction is to run everything) with a `::warning::` on stderr naming the
failure, never a red run: a transient API error must not be an alarm.
"""
import argparse
import json
import subprocess
import sys
import time
from typing import Callable

WORKFLOW = "ci.yml"
VERDICTS = ("success", "failure")
READ_TRIES = 3
READ_PAUSE_SECONDS = 5
READ_ERRORS = (subprocess.CalledProcessError, KeyError, json.JSONDecodeError)
Gh = Callable[[list[str]], str]


def real_gh(args: list[str]) -> str:
    return subprocess.run(["gh", *args], capture_output=True, text=True, check=True).stdout


def last_verdict_sha(gh: Gh, repo: str) -> str | None:
    """Head SHA of the newest completed scheduled run with a verdict, newest first."""
    runs = json.loads(
        gh(["api", f"repos/{repo}/actions/workflows/{WORKFLOW}/runs?event=schedule&status=completed&per_page=20"])
    )["workflow_runs"]
    return next((r["head_sha"] for r in runs if r.get("conclusion") in VERDICTS), None)


def is_noop(gh: Gh, repo: str, sha: str) -> bool:
    return last_verdict_sha(gh, repo) == sha


def decide(gh: Gh, repo: str, sha: str, sleep: Callable[[float], None] | None = None) -> tuple[bool, str | None]:
    """(noop, warning). The read is retried with a growing pause; when every try fails the run is
    not a no-op and the warning names the last failure."""
    pause = sleep or time.sleep
    last: Exception | None = None
    for attempt in range(READ_TRIES):
        try:
            return is_noop(gh, repo, sha), None
        except READ_ERRORS as err:
            last = err
            if attempt + 1 < READ_TRIES:
                pause(READ_PAUSE_SECONDS * (attempt + 1))
    return False, (
        f"ci_hourly_noop: could not read the last scheduled run after {READ_TRIES} tries ({last!r}); "
        "running everything (noop=false)"
    )


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--repo", required=True)
    ap.add_argument("--sha", required=True)
    args = ap.parse_args(argv)
    noop, warning = decide(real_gh, args.repo, args.sha)
    if warning:
        print(f"::warning::{warning}", file=sys.stderr)
    print(f"noop={'true' if noop else 'false'}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
