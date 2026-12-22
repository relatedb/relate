#!/usr/bin/env python3
"""Decide what one overfit-audit run audits: the commit, the mode, the shards.

    python3 -I scripts/overfit/plan.py --event schedule|workflow_dispatch --default-sha SHA \\
        --day-of-month N [--sha-input S] [--full true|false] [--shards-input a,b] \\
        [--issues FILE] [--repo DIR] [--map FILE]

Prints one JSON object: `sha`, `mode`, `base`, `shards`, `reason`. Modes:

  calibration  a dispatch named a commit: every shard (or `--shards-input`)
               of that commit; never recorded as the base of a later run
  subset       a dispatch named shards on the current commit; never recorded
  full         `--full`, a scheduled run on days 1-7 of the month (the monthly
               sweep), or no previous complete audit to diff against
  changed      the shards owning a file changed since the last audited commit

The last audited commit is the newest issue of this lane's bot account whose
marker line says `mode=changed|full complete=1` and whose commit is in the
clone. Issues are inputs read as data: only a 40-hex sha in that fixed
marker shape is used, and anything else falls back to a full sweep.
"""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import shards as sh  # noqa: E402

MARKER = re.compile(r"<!-- overfit-audit: sha=([0-9a-f]{40}) mode=(changed|full) complete=1 -->")
BOT_LOGINS = ("github-actions", "app/github-actions")
SHA_INPUT = re.compile(r"^[0-9a-fA-F]{7,40}$")
FULL_SWEEP_DAYS = 7  # the monthly sweep: a scheduled run in the first week


def last_audited(issues: list, has_commit) -> str:
    """The newest complete audited sha among `issues` (newest first), or ''."""
    for issue in issues:
        author = issue.get("author") if isinstance(issue, dict) else None
        if not isinstance(author, dict) or author.get("login") not in BOT_LOGINS:
            continue
        m = MARKER.search(issue.get("body") or "")
        if m and has_commit(m.group(1)):
            return m.group(1)
    return ""


def git_has_commit(repo: Path):
    def has(sha: str) -> bool:
        return subprocess.run(["git", "-C", str(repo), "cat-file", "-e", f"{sha}^{{commit}}"], capture_output=True, check=False).returncode == 0

    return has


def resolve(repo: Path, rev: str) -> str:
    r = subprocess.run(["git", "-C", str(repo), "rev-parse", "--verify", "--end-of-options", f"{rev}^{{commit}}"], capture_output=True, text=True, check=False)
    if r.returncode != 0:
        raise ValueError(f"not a commit in this clone: {rev}")
    return r.stdout.strip()


def plan(*, event: str, default_sha: str, day: int, sha_input: str, full: bool, shards_input: list, issues: list, repo: Path, shard_map: dict, has_commit=None) -> dict:
    has_commit = has_commit or git_has_commit(repo)
    if sha_input and not SHA_INPUT.match(sha_input):
        raise ValueError("the sha input is not 7-40 hex characters")
    sha = resolve(repo, sha_input or default_sha)
    base, reason = "", ""
    if sha_input:
        mode, reason = "calibration", "a commit was named: audit it as given"
    elif shards_input:
        mode, reason = "subset", "shards were named"
    elif full:
        mode, reason = "full", "full was requested"
    elif event == "schedule" and day <= FULL_SWEEP_DAYS:
        mode, reason = "full", "monthly full sweep (first week of the month)"
    else:
        base = last_audited(issues, has_commit)
        if base:
            mode, reason = "changed", "files changed since the last complete audit"
        else:
            mode, reason = "full", "no previous complete audit in this clone: full sweep"
    changed = sh.changed_files(repo, base, sha) if mode == "changed" else None
    chosen = sh.select(shard_map, full=mode in ("full", "calibration"), names=shards_input, changed=changed)
    return {"sha": sha, "mode": mode, "base": base, "shards": chosen, "reason": reason}


def _flag(text: str) -> bool:
    """The workflow's boolean input: `true`, `false`, or empty (a scheduled run has no inputs)."""
    v = text.strip()
    if v not in ("", "true", "false"):
        raise ValueError(f"--full must be true or false, not {v!r}")
    return v == "true"


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--event", required=True, choices=("schedule", "workflow_dispatch"))
    ap.add_argument("--default-sha", required=True, help="the commit a run without a sha input audits")
    ap.add_argument("--day-of-month", type=int, required=True)
    ap.add_argument("--sha-input", default="")
    ap.add_argument("--full", default="false")
    ap.add_argument("--shards-input", default="")
    ap.add_argument("--issues", help="JSON from `gh issue list --json author,body` (newest first)")
    ap.add_argument("--repo", default=".")
    ap.add_argument("--map", default=str(sh.MAP_PATH))
    a = ap.parse_args(argv)
    try:
        issues = json.loads(Path(a.issues).read_text(encoding="utf-8")) if a.issues else []
        if not isinstance(issues, list):
            raise ValueError("issues JSON is not a list")
        out = plan(
            event=a.event,
            default_sha=a.default_sha,
            day=a.day_of_month,
            sha_input=a.sha_input.strip(),
            full=_flag(a.full),
            shards_input=[x.strip() for x in a.shards_input.split(",") if x.strip()],
            issues=issues,
            repo=Path(a.repo),
            shard_map=sh.load_map(Path(a.map)),
        )
    except (OSError, ValueError, RuntimeError) as e:
        print(f"plan: {e}", file=sys.stderr)
        return 2
    print(json.dumps(out, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
