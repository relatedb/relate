#!/usr/bin/env python3
"""Whether this hourly full-matrix run has anything new to test (ADR-1029).

The hourly `ci.yml` run on `main` exits early when `HEAD` equals the commit of
the last scheduled run that reached a verdict (success or failure; a cancelled
run proved nothing). A red result on that commit already alerted, and the
same tree would only repeat it.

Usage: ci_hourly_noop.py --repo OWNER/NAME --sha SHA      (needs `gh` + GH_TOKEN)
Prints `noop=true` or `noop=false` (the $GITHUB_OUTPUT line) and exits 0;
a read failure exits 1, so a run never skips on a guess.
"""
import argparse
import json
import subprocess
import sys
from typing import Callable

WORKFLOW = "ci.yml"
VERDICTS = ("success", "failure")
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


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--repo", required=True)
    ap.add_argument("--sha", required=True)
    args = ap.parse_args(argv)
    try:
        noop = is_noop(real_gh, args.repo, args.sha)
    except (subprocess.CalledProcessError, KeyError, json.JSONDecodeError) as err:
        print(f"ci_hourly_noop: could not read the last scheduled run ({err}); the run proceeds in full", file=sys.stderr)
        return 1
    print(f"noop={'true' if noop else 'false'}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
