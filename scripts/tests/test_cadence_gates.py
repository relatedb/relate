#!/usr/bin/env python3
"""A gate step of a cadence lane runs even when an unrelated step before it
failed: one red step must not silently skip the gates behind it (the wasm-full
lane was red 18 days on its first gate with the two gates behind it skipped).
Each step from the lane's first gate on carries `!cancelled()` or `always()`;
a step that needs a build names that build's outcome, so a failed build skips
exactly its dependents."""

import re
import unittest
from typing import Any

import yaml
from script_loader import ROOT

# job -> the first gate step (it runs behind setup steps and keeps the default
# `if`, except in wasm-full where the install steps are not gates); every
# later step carries a status function.
LANES = {
    "wasm-full": ("Browser smoke tests (headless Firefox)", True),
    "os-sweep": ("Filesystem depth (storage)", False),
    "large-fixtures": ("Fraud fixtures, full scale", False),
}

# wasm-full: step-name prefix -> the build step ids it needs to have succeeded.
NEEDS = {
    "WASM API examples": ["bundle"],
    "WASM cross-thread cancel": ["bundle"],
    "WASM batched-call budget": ["bundle"],
    "WASM workspace limit": ["bundle"],
    "WASM host-stack budget": ["bundle"],
    "WASM nesting caps at each construct": ["bundle"],
    "WASM exported bundle reads back": ["bundle", "cli"],
    "WASM dead-module latch": ["probe"],
}
STATUS = re.compile(r"!cancelled\(\)|always\(\)")


def jobs() -> dict[str, Any]:
    return yaml.safe_load((ROOT / ".github/workflows/background-cadences.yml").read_text())["jobs"]


def lane_steps(job: str) -> list[dict[str, Any]]:
    first, inclusive = LANES[job]
    steps = jobs()[job]["steps"]
    index = next(i for i, s in enumerate(steps) if s.get("name") == first)
    return steps[index if inclusive else index + 1 :]


class CadenceGatesRunAnyway(unittest.TestCase):
    def test_no_gate_step_is_skipped_by_an_unrelated_failure(self):
        for job in LANES:
            for step in lane_steps(job):
                with self.subTest(job=job, step=step.get("name", step.get("uses"))):
                    self.assertRegex(
                        str(step.get("if", "")),
                        STATUS,
                        f"{job}: step `{step.get('name', step.get('uses'))}` is skipped when an earlier "
                        "step fails; add `if: ${{ !cancelled() }}` (and `&& steps.<build>.outcome == "
                        "'success'` when it needs a build) so one red step cannot hide the gates behind it",
                    )

    def test_a_step_that_needs_a_build_names_its_outcome(self):
        by_prefix = {p: s for s in lane_steps("wasm-full") for p in NEEDS if s.get("name", "").startswith(p)}
        self.assertEqual(sorted(by_prefix), sorted(NEEDS), "every dependent step exists")
        for prefix, step in by_prefix.items():
            for build in NEEDS[prefix]:
                self.assertIn(f"steps.{build}.outcome == 'success'", step["if"], prefix)

    def test_the_builds_have_their_ids(self):
        ids = {s.get("id") for s in lane_steps("wasm-full")}
        self.assertTrue({"bundle", "cli", "probe"} <= ids)


class RedStreakJob(unittest.TestCase):
    def test_the_alert_job_runs_nightly_with_a_timeout_and_issue_scope(self):
        job = jobs()["cadence-red-streak"]
        self.assertIn("30 3 * * *", job["if"])
        self.assertIsInstance(job["timeout-minutes"], int)
        self.assertEqual(job["permissions"], {"actions": "read", "contents": "read", "issues": "write"})
        self.assertEqual(job["steps"][-1]["run"].strip(), "python3 scripts/cadence_red_streak.py")


if __name__ == "__main__":
    unittest.main()
