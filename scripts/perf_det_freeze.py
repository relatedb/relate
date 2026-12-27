#!/usr/bin/env python3
"""The perf-det baseline re-freeze (ADR-1006): the two steps of the
`perf-det-freeze` workflow, run from the DEFAULT branch's checkout, never from
a pull request's code.

  perf_det_freeze.py plan   --repo OWNER/NAME --pr N --out DIR [--baselines DIR]
  perf_det_freeze.py commit --repo OWNER/NAME --pr N --plan DIR --expect-plan-sha256 HEX

`plan` resolves the pull request (open, from this repository, never a fork,
head a full 40-hex SHA), takes the counts the pull request's own `perf-det`
run uploaded for that exact head, normalises them into the baseline file,
compares them with the committed baseline (improvement-only: nothing worse),
and writes DIR/baseline.json and DIR/plan.json. It prints `key=value` lines
for $GITHUB_OUTPUT. `commit` verifies the plan's SHA-256 (which holds the file's) and that the head did
not move, then creates one commit on the planned head that changes only that
file and moves the branch with a non-forced update, through the git data API:
no checkout of the pull request, nothing built or run.

Exit 0 on success, 1 on a refusal (the message names the fix).
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import re
import sys
import tempfile
import urllib.parse
from pathlib import Path
from typing import Callable, NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parent / "lib"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import perf_det_compare as compare  # noqa: E402
import remediation  # noqa: E402
import label_approval  # noqa: E402
from gh import field, flatten_pages, run_gh  # noqa: E402

WORKFLOW = "ci.yml"  # the perf-det check is a job of the CI run (ADR-1053)
JOB = "perf-det / Exact work counts"
GATE_STEP = "Gate on the committed baseline"  # the step of perf-det.yml that fails a drop
REPORT_ONLY_STEP = "Measure the base"  # continue-on-error in perf-det.yml: red here is not the job's verdict
ARTIFACT = "perf-det-counts"
APPROVAL_LABEL = compare.APPROVAL_LABEL
HEX40 = re.compile(r"^[0-9a-f]{40}$")
# The report fields that vary per run and carry no count.
VOLATILE = ("started_unix",)

# The measuring harness: what turns a run into counts. A pull request that
# changes any of it can change what the counter sees, so it never re-freezes
# on the author's say alone; it takes the maintainer path (approval label and
# environment) like a regression. This table is the one list; the plan job
# reads it from the default branch's checkout, never from the pull request.
HARNESS_PREFIXES = (
    "testing/relate-query-latency/",  # the counting window, the query set (workloads/), the answer checks
    "testing/relate-test-support/",  # the counting allocator
    "testing/relate-datasets/",  # the generated data the counts are taken over
    "rust-toolchain.toml",  # the compiler that decides what is allocated
    ".github/actions/setup-rust-ci/",  # the toolchain and build setup of the lane
    "scripts/perf_det_",  # measure, compare, freeze, variance and their tests
    ".github/workflows/perf-det.yml",
    ".github/workflows/perf-det-freeze.yml",
    ".github/workflows/ci.yml",  # the `perf-det` job that calls the check and the CI gate that waits for it (ADR-1053)
    ".github/perf-det-paths.txt",  # the list that arms the check: narrowing it switches the gate off (ADR-1053)
)

Gh = Callable[[list[str]], str]


class FreezeError(Exception):
    pass


def refuse(message: str, fix: str, escalate: str | None = None) -> FreezeError:
    return FreezeError(
        message
        + remediation.block(
            "perf-det re-freeze",
            "ADR-1006: the re-freeze reads the pull request's own counts and runs none of its code; "
            "it writes only improvements, and only for a head whose own `perf-det / Exact work counts` job is green.",
            fix,
            escalate,
        )
    )


def real_gh(args: list[str]) -> str:
    return run_gh(["gh", *args], error=FreezeError)


def validate_pr(pr: dict, repo: str) -> tuple[str, str]:
    """(head sha, head branch) of an open pull request from this repository."""
    if pr.get("state") != "open":
        raise refuse(f"pull request is {pr.get('state')!r}, not open", "re-freeze only an open pull request")
    head = pr.get("head") or {}
    source = (head.get("repo") or {}).get("full_name")
    if source != repo or (head.get("repo") or {}).get("fork"):
        raise refuse(
            f"the head is from {source!r}, not {repo!r}",
            "a fork's pull request is never re-frozen by this workflow: a maintainer commits the baseline",
            "a fork contributor needs the baseline moved: ask a maintainer",
        )
    sha, ref = head.get("sha"), head.get("ref")
    if not isinstance(sha, str) or not HEX40.match(sha):
        raise refuse(f"the head is not a full 40-hex commit: {sha!r}", "re-run once the pull request has a head")
    if not isinstance(ref, str) or not ref:
        raise refuse("the head has no branch name", "re-run once the pull request has a head")
    return sha, ref


class Selected(NamedTuple):
    run_id: int
    red: bool  # the perf-det job is red only on the gate step: a candidate pure drop


def red_only_on_the_gate(job: dict) -> bool:
    """Whether the job's one failed step is the gate (REL8-4433).

    The gate fails a pure count drop (a drop moves the baseline), so the job
    the freeze needs is red exactly when there is something to freeze. A red
    job is accepted only when its step rows say every other step finished
    green or skipped, the counts upload included; the plan then recomputes
    the comparison from the artifact and refuses unless it is a pure drop, so
    a red from anything else never reaches a commit."""
    steps = job.get("steps")
    if job.get("name") != JOB or job.get("conclusion") != "failure" or not isinstance(steps, list):
        return False
    gate = [s for s in steps if s.get("name") == GATE_STEP]
    if len(gate) != 1 or gate[0].get("conclusion") != "failure":
        return False
    return all(
        s.get("conclusion") in ("success", "skipped")
        for s in steps
        if s.get("name") not in (GATE_STEP, REPORT_ONLY_STEP)
    )


def select_run(runs: list[dict], sha: str, jobs_of: Callable[[int], list[dict]]) -> Selected:
    """The newest `ci.yml` pull_request run for exactly `sha` whose perf-det job succeeded.

    The success test is per job (ADR-1053): a run that is red or still
    running elsewhere still freezes a green perf-det. With no such run, the
    newest run whose perf-det job is red only on the gate step is returned
    marked `red` (ADR-1057); `plan` proves its counts are a pure drop. Each
    run's jobs are fetched once."""
    candidates = [r for r in runs if r.get("head_sha") == sha and r.get("event") == "pull_request"]
    red: int | None = None
    for run in sorted(candidates, key=lambda r: field(r, "created_at", str, error=FreezeError), reverse=True):
        run_id = field(run, "id", int, error=FreezeError)
        jobs = jobs_of(run_id)
        if any(j.get("name") == JOB and j.get("conclusion") == "success" for j in jobs):
            return Selected(run_id, False)
        if red is None and any(red_only_on_the_gate(j) for j in jobs):
            red = run_id
    if red is not None:
        return Selected(red, True)
    raise refuse(
        f"no successful perf-det job for head {sha}",
        "wait for the pull request's `perf-det / Exact work counts` job on this exact head (a new push needs a new run), "
        "then dispatch again; the check runs only when files that can move a count change; a job that failed before "
        "the gate (build, measurement, answer check) has nothing to freeze",
        "the change touches nothing perf-det measures: there is nothing to re-freeze",
    )


def normalise(report: dict) -> str:
    """The baseline text of a report: the same document minus the per-run fields."""
    body = {k: v for k, v in report.items() if k not in VOLATILE}
    return json.dumps(body, indent=2) + "\n"


def baseline_path(report: dict) -> str:
    return f"baselines/perf-det-{report['os']}-{report['arch']}.json"


def harness_files(gh: Gh, repo: str, pr_number: int) -> list[str]:
    """The pull request's changed files (old names of renames too) that sit in the measuring harness."""
    pages = json.loads(gh(["api", "--paginate", "--slurp", f"repos/{repo}/pulls/{pr_number}/files?per_page=100"]))
    entries = flatten_pages(pages, "pull request files", error=FreezeError)
    names = []
    for entry in entries:
        names.append(field(entry, "filename", str, error=FreezeError))
        previous = field(entry, "previous_filename", str, error=FreezeError, optional=True)
        if previous:
            names.append(previous)
    return sorted({n for n in names if n.startswith(HARNESS_PREFIXES)})


def verdict(approval: Callable[[str, int, str], bool] | None, repo: str, pr_number: int) -> bool:
    """Whether a maintainer other than the author applied the label after the head's push
    (scripts/label_approval.py); a bare label on the pull request never counts."""
    approval = approval or label_approval.approval_verdict  # looked up at call time
    try:
        return approval(repo, pr_number, APPROVAL_LABEL)
    except label_approval.ApprovalError as err:
        raise refuse(f"the approval could not be read: {err}", "re-run the workflow; the label events could not be fetched") from err


def plan(repo: str, pr_number: int, out: Path, baselines_root: Path, gh: Gh = real_gh,
         approval: Callable[[str, int, str], bool] | None = None) -> dict:
    pr = json.loads(gh(["api", f"repos/{repo}/pulls/{pr_number}"]))
    sha, ref = validate_pr(pr, repo)
    runs = json.loads(
        gh(["api", f"repos/{repo}/actions/workflows/{WORKFLOW}/runs?head_sha={sha}&event=pull_request&per_page=50"])
    ).get("workflow_runs", [])

    def jobs_of(run_id: int) -> list[dict]:
        jobs: list[dict] = []
        page = 1
        while True:
            got = json.loads(gh(["api", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100&page={page}"])).get("jobs", [])
            jobs += got
            if len(got) < 100:
                return jobs
            page += 1

    run_id, red = select_run(runs, sha, jobs_of)
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        gh(["run", "download", str(run_id), "-R", repo, "-n", ARTIFACT, "-D", tmp])
        counts = Path(tmp, "head.json")
        if not counts.is_file():
            raise refuse(f"run {run_id} uploaded no head.json", "re-run the pull request's `perf-det / Exact work counts` job")
        report = json.loads(counts.read_text())
    path = baseline_path(report)
    current = baselines_root / path
    if not current.is_file():
        raise refuse(
            f"the default branch has no {path}",
            "there is no baseline for this platform to improve on: a maintainer commits the first one",
            "always: a first baseline is a maintainer act",
        )
    text = normalise(report)
    (out / "baseline.json").write_text(text)
    try:
        rows = compare.moves(compare.load(str(current)), report)
    except compare.NotComparable as err:
        raise refuse(f"the counts are not comparable with the committed baseline: {err}", "re-run on the runner class the baseline was frozen on") from err
    regressed = any(m.regressed for m in rows)
    if red and (regressed or not rows):
        raise refuse(
            f"run {run_id}'s perf-det job is red on the gate but its counts are not a pure drop against the committed baseline",
            "fix the cause the gate step printed (a rise is fixed in code); a count that equals the baseline has nothing to freeze",
            "the gate is red for a reason the counts do not show: ask a maintainer",
        )
    touched = harness_files(gh, repo, pr_number)
    maintainer = regressed or bool(touched)
    result = {
        "pr": pr_number,
        "head_sha": sha,
        "head_ref": ref,
        "path": path,
        "sha256": hashlib.sha256(text.encode()).hexdigest(),
        "regressed": regressed,
        "harness_touched": touched,
        "maintainer_path": maintainer,
        "approved": maintainer and verdict(approval, repo, pr_number),
        "moves": len(rows),
    }
    plan_text = json.dumps(result, indent=2) + "\n"
    (out / "plan.json").write_text(plan_text)
    result["plan_sha256"] = hashlib.sha256(plan_text.encode()).hexdigest()
    if not rows:
        sys.stderr.write("perf-det: no count differs from the committed baseline; nothing to commit\n")
    return result


def commit(repo: str, pr_number: int, plan_dir: Path, expect_plan_sha256: str, gh: Gh = real_gh) -> str:
    """Write the one planned file as a commit whose parent is the planned head,
    then move the branch with a non-forced update: a head that moved after the
    check makes the update refuse, so nothing is overwritten."""
    plan_text = (plan_dir / "plan.json").read_text()
    if hashlib.sha256(plan_text.encode()).hexdigest() != expect_plan_sha256:
        raise refuse(
            "the plan file does not match the digest the plan job computed",
            "re-run the whole workflow; the artifact was altered or replaced between the jobs",
            "it happens again: stop, treat it as tampering, tell the human driver",
        )
    info = json.loads(plan_text)
    text = (plan_dir / "baseline.json").read_text()
    if hashlib.sha256(text.encode()).hexdigest() != info["sha256"]:
        raise refuse(
            "the baseline file does not match the digest in the plan",
            "re-run the whole workflow; the artifact was altered or replaced between the jobs",
            "it happens again: stop, treat it as tampering, tell the human driver",
        )
    pr = json.loads(gh(["api", f"repos/{repo}/pulls/{pr_number}"]))
    sha, ref = validate_pr(pr, repo)
    if sha != info["head_sha"] or ref != info["head_ref"]:
        raise refuse(
            f"the head moved from {info['head_sha']} to {sha} since the plan",
            "wait for the `perf-det / Exact work counts` job on the new head and dispatch again",
        )
    path = info["path"]
    if not path.startswith("baselines/perf-det-") or "/" in path[len("baselines/"):]:
        raise refuse(f"the planned path {path!r} is not a perf-det baseline", "re-run the whole workflow")
    base_tree = json.loads(gh(["api", f"repos/{repo}/git/commits/{sha}"]))["tree"]["sha"]
    blob = json.loads(gh_post(gh, f"repos/{repo}/git/blobs", {"content": base64.b64encode(text.encode()).decode(), "encoding": "base64"}))["sha"]
    tree = json.loads(gh_post(gh, f"repos/{repo}/git/trees", {"base_tree": base_tree, "tree": [{"path": path, "mode": "100644", "type": "blob", "sha": blob}]}))["sha"]
    message = f"perf-det: re-freeze {path} from the counts of {sha[:12]} (ADR-0992, ADR-1006)"
    new = json.loads(gh_post(gh, f"repos/{repo}/git/commits", {"message": message, "tree": tree, "parents": [sha]}))["sha"]
    gh_post(gh, f"repos/{repo}/git/refs/heads/{urllib.parse.quote(ref, safe='/')}", {"sha": new, "force": False}, method="PATCH")
    return path


def gh_post(gh: Gh, url: str, body: dict, method: str = "POST") -> str:
    """One JSON-bodied gh api write (the body travels in a temporary file)."""
    with tempfile.NamedTemporaryFile("w", suffix=".json") as f:
        json.dump(body, f)
        f.flush()
        return gh(["api", "-X", method, url, "--input", f.name])


def main(argv: list[str]) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    pp = sub.add_parser("plan")
    pp.add_argument("--repo", required=True)
    pp.add_argument("--pr", type=int, required=True)
    pp.add_argument("--out", required=True)
    pp.add_argument("--baselines", default=".")
    cp = sub.add_parser("commit")
    cp.add_argument("--repo", required=True)
    cp.add_argument("--pr", type=int, required=True)
    cp.add_argument("--plan", required=True)
    cp.add_argument("--expect-plan-sha256", required=True)
    args = p.parse_args(argv)
    try:
        if args.cmd == "plan":
            r = plan(args.repo, args.pr, Path(args.out), Path(args.baselines))
            for key in ("head_sha", "plan_sha256", "regressed", "maintainer_path", "approved", "moves"):
                print(f"{key}={str(r[key]).lower() if isinstance(r[key], bool) else r[key]}")
        else:
            print(f"committed {commit(args.repo, args.pr, Path(args.plan), args.expect_plan_sha256)}")
    except FreezeError as err:
        print(f"perf-det-freeze: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
