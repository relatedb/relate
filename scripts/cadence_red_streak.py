#!/usr/bin/env python3
"""Cadence red-streak alert: a scheduled job that stays red gets one issue.

A scheduled lane is nobody's PR, so a red one is easy to stop seeing: the
`wasm-full` job was red for 18 days (73 of its last 80 runs) on its
browser-smoke step, and the two wasm gate steps behind it were skipped every
time. This reads the recent scheduled runs of every workflow that has a
`schedule:` trigger and, per job:

  * after STREAK consecutive reds it files one issue (or comments on the open
    one) naming the failing step, the first error lines of its log (the step
    name alone misled) and the gate rows whose steps were skipped;
  * on the next green it comments and closes the issue;
  * it comments once per streak state: a run that finds the newest red run
    unchanged since the last comment (the marker line in the issue) posts
    nothing, so a daily alert does not repeat itself;
  * an open issue whose workflow no longer declares a `schedule:` is closed
    with a comment saying so, since no new scheduled run will ever turn it
    green; such a workflow's old runs are never read as a streak.

STREAK is 3: one red is a flake or a runner incident and two can be
coincidence, three in a row is a defect; at the 6-hourly cadence three reds
are 18 hours, and at a nightly cadence three days, against 18 days unseen.
The hourly full run of ci.yml on main alerts on its first red
(STREAK_BY_WORKFLOW; ADR-1029): a red main is built on within the hour.
A `skipped` job (its schedule did not match) and a `cancelled` one carry no
verdict: they neither extend nor end a streak. The skipped steps map to gate
rows through the ADR numbers in the step names (the ADR column of
docs/testing/verification-gates.md).

Usage: cadence_red_streak.py [ROOT] [--only WORKFLOW.yml] [--current-run RUN_ID]
(needs GITHUB_REPOSITORY and an
authenticated `gh`, GH_TOKEN in CI; ROOT defaults to the repository)
Exit 0 whether or not an issue was filed: the issue is the signal.
"""
import argparse
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

STREAK = 3
# A workflow whose red must alert sooner than the cadence default. The hourly
# full run of ci.yml on main (ADR-1029) alerts on its FIRST red: a red main is
# built on within the hour, where a nightly lane can afford three days.
STREAK_BY_WORKFLOW = {"ci.yml": 1}
EXCERPT_LINES = 8
EXCERPT_WIDTH = 300
# What a job log calls its first failures: the runner's error annotation, a
# compiler or tool `error:`, a Rust panic, a test runner's FAILED.
# What a failing log says about the cause: cargo/rustc errors, a Rust panic and
# its message, a thread that overflowed its stack, a Windows NTSTATUS exit
# (git-bash maps a crashed child to exit 127, which says nothing), a failed
# test run. The two Windows excerpts in scripts/tests/fixtures/cadence-logs are
# real job logs this has to quote.
ERROR_LINE = re.compile(
    r"##\[error\]|\berror(\[[^\]]*\])?:|panicked at|\bFAILED\b"
    r"|has overflowed its stack|\bSTATUS_[A-Z_]+\b|called `Result::unwrap\(\)` on an `Err` value"
)
TIMESTAMP = re.compile(r"^\ufeff?\d{4}-\d\d-\d\dT[\d:.]+Z ")
# Terminal escapes in a job log (colour codes, cursor moves, OSC titles): the
# excerpt is text for an issue, so they are removed before matching.
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
# The newest red run an issue text already reported; a run that finds the same
# run id posts nothing.
# The login the workflow token posts as: the only author whose markers count.
AUTOMATION = ("github-actions", "app/github-actions")
MARKER = re.compile(r"<!-- cadence-red-streak newest-run=(\d+) -->")
LOOKBACK_RUNS = 12
TITLE_PREFIX = "Cadence red streak"
RED, GREEN = "failure", "success"
Gh = Callable[[list[str]], str]


@dataclass(frozen=True)
class JobRun:
    run_id: int
    job_id: int
    conclusion: str
    url: str
    failing_step: str
    skipped_steps: tuple[str, ...]


def scheduled_workflows(root: Path) -> list[str]:
    """Workflow files that have a `schedule:` trigger."""
    return sorted(
        p.name
        for p in (root / ".github/workflows").glob("*.y*ml")
        if re.search(r"(?m)^  schedule:", p.read_text())
    )


def threshold(workflow: str) -> int:
    return STREAK_BY_WORKFLOW.get(workflow, STREAK)


def history(gh: Gh, repo: str, workflow: str, current_run: int | None = None) -> dict[str, list[JobRun]]:
    """Each job's recent completed scheduled runs, newest first. `current_run`
    is a run still in progress (the alert job runs inside the run it judges):
    it is read first, its unfinished jobs carry no verdict."""
    runs = json.loads(
        gh(["api", f"repos/{repo}/actions/workflows/{workflow}/runs?event=schedule&status=completed&per_page={LOOKBACK_RUNS}"])
    )["workflow_runs"]
    if current_run is not None and all(r["id"] != current_run for r in runs):
        runs = [json.loads(gh(["api", f"repos/{repo}/actions/runs/{current_run}"])), *runs]
    jobs: dict[str, list[JobRun]] = {}
    for run in runs:
        listed = json.loads(gh(["api", f"repos/{repo}/actions/runs/{run['id']}/jobs?per_page=100"]))["jobs"]
        for job in listed:
            steps = job.get("steps", [])
            failing = next((s["name"] for s in steps if s.get("conclusion") == "failure"), "")
            skipped = tuple(s["name"] for s in steps if s.get("conclusion") == "skipped")
            jobs.setdefault(job["name"], []).append(
                JobRun(run["id"], job.get("id", 0), job.get("conclusion") or "", job.get("html_url", ""), failing, skipped)
            )
    return jobs


def streak(runs: list[JobRun]) -> list[JobRun]:
    """The leading consecutive reds, newest first; skipped and cancelled carry no verdict."""
    reds = []
    for run in runs:
        if run.conclusion in ("skipped", "cancelled", ""):
            continue
        if run.conclusion != RED:
            break
        reds.append(run)
    return reds


def is_green(runs: list[JobRun]) -> bool:
    """The newest run with a verdict is a success."""
    return next((r.conclusion == GREEN for r in runs if r.conclusion not in ("skipped", "cancelled", "")), False)


def gate_rows(skipped: tuple[str, ...], gates_md: str) -> list[str]:
    """First cells of the gate rows whose ADR cell names an ADR the skipped steps cite."""
    adrs = sorted({m for step in skipped for m in re.findall(r"ADR-(\d{4})", step)})
    rows = []
    for line in gates_md.splitlines():
        if not line.startswith("| ") or line.startswith("| ---"):
            continue
        cells = [c.strip() for c in line.split(" | ")]
        if any(f"ADR-{a}" in line or f"/{a}-" in line for a in adrs) and cells[0].lstrip("| ") not in rows:
            rows.append(cells[0].lstrip("| "))
    return rows


def error_excerpt(gh: Gh, repo: str, run: JobRun) -> str:
    """The first error lines of the failing job's log, bounded; the step name
    alone misled in every case so far (a 'fetch failure' was `cargo run could
    not determine which binary to run`). The log can be gone (a cancelled or
    expired job answers 404): say so rather than leave the section blank."""
    try:
        # `gh api` refuses a response that holds terminal escapes unless told
        # otherwise; the escapes are stripped below.
        log = gh(["api", "--allow-escape-sequences", f"repos/{repo}/actions/jobs/{run.job_id}/logs"])
    except subprocess.CalledProcessError as e:
        reason = (e.stderr or "").strip().splitlines()[:1]
        return f"(the job log is not available: {reason[0] if reason else 'gh api failed'})"
    lines = [TIMESTAMP.sub("", ANSI.sub("", l)).strip() for l in log.splitlines()]
    # A code fence in the log must not close the issue's quote block.
    hits = [l[:EXCERPT_WIDTH].replace("\x60\x60\x60", "\x27\x27\x27") for l in lines if ERROR_LINE.search(l)][:EXCERPT_LINES]
    return "\n".join(hits) if hits else "(the log has no ##[error], error:, panicked at or FAILED line)"


def body(workflow: str, job: str, reds: list[JobRun], gates_md: str, excerpt: str) -> str:
    first = reds[0]
    rows = gate_rows(first.skipped_steps, gates_md)
    lines = [
        f"`{workflow}` job `{job}` has been red for its last {len(reds)} scheduled runs "
        f"(newest: {first.url or first.run_id}).",
        "",
        f"- failing step: `{first.failing_step or 'none recorded (a setup or runner failure)'}`",
        f"- steps skipped behind it in the newest run ({len(first.skipped_steps)}): "
        + (", ".join(f"`{s}`" for s in first.skipped_steps) or "none"),
        "- gate rows those steps run (docs/testing/verification-gates.md): "
        + (", ".join(f"**{r}**" for r in rows) or "none identified by ADR number; read the skipped steps"),
        "",
        "First error lines of the newest failing run's log:",
        "\x60\x60\x60",
        excerpt,
        "\x60\x60\x60",
        "",
        "A red cadence that nobody reads hides the gates behind it. Investigate the failing step; a",
        "timeout is a hang to find, not a limit to raise. This issue closes itself on the next green run.",
        "",
        "Runs: " + ", ".join(str(r.run_id) for r in reds),
        f"<!-- cadence-red-streak newest-run={first.run_id} -->",
    ]
    return "\n".join(lines)


def open_issue(gh: Gh, title: str) -> str | None:
    listed = json.loads(
        gh(["issue", "list", "--state", "open", "--search", f'in:title "{title}"', "--json", "number,title"])
    )
    return next((str(i["number"]) for i in listed if i["title"] == title), None)


def reported_run(gh: Gh, number: str) -> int | None:
    """The newest red run the issue's last cadence text reported. Only text this
    script posted counts: the alert runs with the workflow token, so its issue
    and comments are authored by AUTOMATION; a marker in anyone else's comment
    (or in an issue someone else filed under the same title) is data, never a
    reason to stay silent."""
    issue = json.loads(gh(["issue", "view", number, "--json", "author,body,comments"]))
    texts = []
    if (issue.get("author") or {}).get("login") in AUTOMATION:
        texts.append(issue.get("body") or "")
    texts += [
        c.get("body") or "" for c in issue.get("comments", []) if (c.get("author") or {}).get("login") in AUTOMATION
    ]
    found = [int(m) for t in texts for m in MARKER.findall(t)]
    return found[-1] if found else None


def retire_unscheduled(gh: Gh, scheduled: list[str], only: str | None) -> list[str]:
    """Close the open streak issues of workflows that no longer declare a schedule."""
    said = []
    listed = json.loads(
        gh(["issue", "list", "--state", "open", "--limit", "200", "--search", f'in:title "{TITLE_PREFIX}"', "--json", "number,title"])
    )
    for issue in listed:
        match = re.fullmatch(rf"{re.escape(TITLE_PREFIX)}: (\S+\.ya?ml) / .+", issue["title"])
        if not match or match.group(1) in scheduled or (only is not None and match.group(1) != only):
            continue
        number = str(issue["number"])
        gh([
            "issue", "close", number, "--comment",
            f"`{match.group(1)}` no longer declares a `schedule:` trigger on the default branch, so no new "
            "scheduled run will ever turn this streak green; closing it. Its last scheduled runs predate "
            "the change that removed the schedule.",
        ])
        said.append(f"{issue['title']}: the workflow has no schedule any more; closed #{number}")
    return said


def alert(gh: Gh, repo: str, root: Path, only: str | None = None, current_run: int | None = None) -> list[str]:
    gates = (root / "docs/testing/verification-gates.md").read_text()
    said = []
    scheduled = scheduled_workflows(root)
    for workflow in scheduled:
        if only is not None and workflow != only:
            continue
        for job, runs in sorted(history(gh, repo, workflow, current_run if workflow == only else None).items()):
            title = f"{TITLE_PREFIX}: {workflow} / {job}"
            reds = streak(runs)
            existing = open_issue(gh, title)
            if len(reds) >= threshold(workflow):
                if existing and reported_run(gh, existing) == reds[0].run_id:
                    said.append(f"{title}: still red ({len(reds)}); #{existing} already reports run {reds[0].run_id}")
                    continue
                text = body(workflow, job, reds, gates, error_excerpt(gh, repo, reds[0]))
                if existing:
                    gh(["issue", "comment", existing, "--body", text])
                    said.append(f"{title}: still red ({len(reds)}); commented on #{existing}")
                else:
                    gh(["issue", "create", "--title", title, "--body", text])
                    said.append(f"{title}: red {len(reds)} runs; filed")
            elif existing and is_green(runs):
                gh(["issue", "close", existing, "--comment", f"Green again in run {runs[0].run_id}; closing."])
                said.append(f"{title}: green; closed #{existing}")
    return said + retire_unscheduled(gh, scheduled, only)


def real_gh(args: list[str]) -> str:
    return subprocess.run(["gh", *args], capture_output=True, text=True, check=True).stdout


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("root", nargs="?", default=str(Path(__file__).resolve().parent.parent))
    ap.add_argument("--only", help="judge this scheduled workflow only (a file name under .github/workflows)")
    ap.add_argument("--current-run", type=int, help="a run in progress to count (the alert job's own run)")
    args = ap.parse_args()
    if args.current_run is not None and args.only is None:
        ap.error("--current-run needs --only: a run belongs to one workflow")
    root = Path(args.root)
    repo = os.environ.get("GITHUB_REPOSITORY")
    if not repo:
        print("cadence_red_streak: GITHUB_REPOSITORY is not set", file=sys.stderr)
        return 1
    for line in alert(real_gh, repo, root, args.only, args.current_run) or ["no scheduled job is in a red streak"]:
        print(f"cadence_red_streak: {line}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
