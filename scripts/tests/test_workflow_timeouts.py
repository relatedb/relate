#!/usr/bin/env python3
"""Every job of every workflow runs in a timebox (AGENTS.md: every long-running
command runs in a timebox). A job without `timeout-minutes` can hold a runner,
and the merge queue behind it, for GitHub's six-hour default; a job that hits
its limit hung, and the fix is to find the hang, not to raise the limit."""

import unittest

import yaml
from script_loader import ROOT

# GitHub's ceiling for a job on a hosted runner.
PLATFORM_CEILING_MINUTES = 360
FLOOR_MINUTES = 1
# A tool download or setup step that takes longer has hung.
SETUP_STEP_MAX_MINUTES = 15

FIX = (
    "Size `timeout-minutes` at three times the largest duration in recent successful runs, "
    "rounded up to 5 (docs/testing/verification-gates.md, 'Job timeouts'); a job that reaches "
    "its limit hung and is a finding to investigate, never a reason to raise the limit."
)


def workflows() -> dict[str, dict]:
    found = {}
    for path in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
        doc = yaml.safe_load(path.read_text())
        if not isinstance(doc, dict) or not isinstance(doc.get("jobs"), dict):
            raise AssertionError(f"{path.name}: not a workflow with a jobs mapping")
        found[path.name] = doc["jobs"]
    return found


def violations() -> list[str]:
    bad = []
    for name, jobs in workflows().items():
        for job_id, job in jobs.items():
            if not isinstance(job, dict):
                bad.append(f"{name}: job `{job_id}` is not a mapping")
                continue
            if "uses" in job:
                # A reusable-workflow call cannot set a timeout; a local one
                # is covered by its own file in this sweep, a remote one is
                # not ours to bound.
                if not str(job["uses"]).startswith(("./", "$/")):
                    bad.append(f"{name}: job `{job_id}` calls a remote workflow `{job['uses']}`")
                continue
            minutes = job.get("timeout-minutes")
            if type(minutes) is not int:
                bad.append(f"{name}: job `{job_id}` has no integer timeout-minutes (got {minutes!r})")
            elif not FLOOR_MINUTES <= minutes <= PLATFORM_CEILING_MINUTES:
                bad.append(
                    f"{name}: job `{job_id}`: {minutes} minutes is not a timebox "
                    f"({FLOOR_MINUTES} to {PLATFORM_CEILING_MINUTES})"
                )
    return bad


def step_violations() -> list[str]:
    """A step that can hang on the network or in a stage ends before its job
    does, so the hang fails the step with its log; a job cancelled at its own
    limit may keep no log at all (REL8-4169)."""
    bad = []
    for name, jobs in workflows().items():
        for job_id, job in jobs.items():
            if not isinstance(job, dict) or "uses" in job:
                continue
            for step in job.get("steps", []):
                uses = str(step.get("uses", ""))
                minutes = step.get("timeout-minutes")
                where = f"{name}: job `{job_id}` step `{step.get('name', uses)}`"
                if uses.startswith("actions/setup-go@"):
                    if type(minutes) is not int or minutes > SETUP_STEP_MAX_MINUTES:
                        bad.append(f"{where} needs timeout-minutes <= {SETUP_STEP_MAX_MINUTES} (got {minutes!r})")
                elif uses == "./.github/actions/gosonic":
                    limit = job.get("timeout-minutes")
                    if type(minutes) is not int or (type(limit) is int and minutes >= limit and limit > 5):
                        bad.append(f"{where} needs its own timeout-minutes below the job's {limit} (got {minutes!r})")
    return bad


class EveryWorkflowJobHasATimebox(unittest.TestCase):
    def test_there_are_workflows_to_check(self):
        self.assertIn("ci.yml", workflows())

    def test_every_job_sets_a_bounded_timeout(self):
        bad = violations()
        self.assertEqual(bad, [], "\n".join(bad) + "\n" + FIX)

    def test_a_hang_prone_step_ends_before_its_job_with_a_log(self):
        bad = step_violations()
        self.assertEqual(bad, [], "\n".join(bad) + "\n" + FIX)


if __name__ == "__main__":
    unittest.main()
