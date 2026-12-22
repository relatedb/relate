#!/usr/bin/env python3
"""Tests for the ci.yml `CI gate` job (ADR-0976): its needs list covers every
job, and its verdict is the workflow's own expression, never repository code."""

import unittest
from typing import Any

import yaml
from script_loader import ROOT

# Jobs of ci.yml the aggregate does not wait for: manual A/B dispatch lanes
# (and the gate itself), and the cache warm-up that runs on main pushes and
# dispatch only (`api-semver-warm`, ADR-0960).
NOT_GATED = {"ci-gate", "test-8core-ab", "python-8core-ab", "api-semver-warm"}

VERDICT_IF = "contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled')"


def ci_jobs() -> dict[str, Any]:
    doc = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
    if not isinstance(doc, dict) or not isinstance(doc.get("jobs"), dict):
        raise AssertionError("ci.yml has no jobs map")
    return doc["jobs"]


def ci_gate_job() -> dict[str, Any]:
    jobs = ci_jobs()
    if "ci-gate" not in jobs:
        raise AssertionError("ci.yml has no ci-gate job")
    return jobs["ci-gate"]


class NeedsList(unittest.TestCase):
    def test_every_ci_job_is_gated_or_explicitly_not(self):
        needs = set(ci_gate_job()["needs"])
        self.assertEqual(set(ci_jobs()), needs | NOT_GATED, "ci-gate needs drifted from ci.yml")
        self.assertFalse(needs & NOT_GATED)


class MainGuards(unittest.TestCase):
    """A docs-only push to main skips the path-filtered Lint, so the guards
    also run on every main push, unfiltered, and the gate waits for them."""

    def test_the_guards_run_on_every_main_push_with_no_path_filter(self):
        job = ci_jobs()["main-guards"]
        self.assertEqual(job["if"], "github.event_name == 'push' && github.ref == 'refs/heads/main'")
        self.assertNotIn("outputs.code", job["if"])
        self.assertEqual(job["needs"], ["changes"])
        script = "\n".join(step.get("run", "") for step in job["steps"])
        self.assertIn('cargo xtask check-guards --base "$BEFORE"', script)

    def test_the_gate_waits_for_them(self):
        self.assertIn("main-guards", ci_gate_job()["needs"])


class VerdictIsTheWorkflows(unittest.TestCase):
    """A pull request must not be able to change the gate's verdict except by
    editing ci.yml itself: no checkout, no repository script in the job."""

    def test_the_gate_runs_always_with_only_inline_steps(self):
        gate = ci_gate_job()
        self.assertEqual(gate["if"], "always()")
        self.assertEqual(
            [(step["name"], sorted(step)) for step in gate["steps"]],
            [
                ("A needed job failed or was cancelled", ["env", "id", "if", "name", "run"]),
                ("Every needed job succeeded or was skipped", ["name", "run"]),
            ],
            "the gate job's steps are exactly the two inline-shell steps",
        )

    def test_the_verdict_is_exactly_the_expression_over_needs(self):
        verdict = next(s for s in ci_gate_job()["steps"] if s.get("id") == "verdict")
        self.assertEqual(verdict["if"], VERDICT_IF)
        self.assertEqual(verdict["run"].strip().splitlines()[-1], "exit 1")


class NoFalseGreen(unittest.TestCase):
    """The gate must not turn green for a run that did not do the work."""

    def test_a_draft_run_reports_under_its_own_context(self):
        name = ci_gate_job()["name"]
        self.assertEqual(
            name, "${{ github.event.pull_request.draft && 'CI gate (draft)' || 'CI gate' }}"
        )

    def test_a_failed_pull_request_diff_fails_change_detection(self):
        detect = next(s for s in ci_jobs()["changes"]["steps"] if s.get("id") == "detect")
        script = detect["run"]
        pr_read = script.index('files="$(git diff --name-only "$range")"')
        tolerant = script.index('files="$(git diff --name-only "$range" 2>/dev/null || true)"')
        self.assertLess(pr_read, tolerant, "the pull_request branch reads the diff strictly")
        self.assertIn("set -euo pipefail", script)


if __name__ == "__main__":
    unittest.main()
