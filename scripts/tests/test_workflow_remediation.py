#!/usr/bin/env python3
"""The failure text of the fuzz and Jepsen lanes carries the remediation block
(why it is a rule, how to fix, escalation) through the shared shell helper:
every step that prints an `::error::` for a lane failure also calls
`remediation`, and the call, run as written, prints the block."""

import subprocess
import unittest

import yaml
from script_loader import ROOT

# workflow file -> the step names whose `::error::` lines are the lane's verdict
LANES = {
    "plan-work-fuzz-nightly.yml": ["Run the target"],
    "jepsen-follow.yml": [
        "Run the follower lane on the lazyfs power-off rig",
        "Run the follower lane (writer kill -9, follower restarts)",
    ],
    "jepsen.yml": [
        "Run the harness (5 clients, kill -9 nemesis)",
    ],
}


def steps(workflow: str) -> dict[str, str]:
    doc = yaml.safe_load((ROOT / ".github/workflows" / workflow).read_text())
    found = {}
    for job in doc["jobs"].values():
        for step in job.get("steps", []):
            if "run" in step and "name" in step:
                found[step["name"]] = step["run"]
    return found


def calls(run: str) -> list[str]:
    """Each `remediation "..." \\ ...` statement of a run script, as written."""
    out, current = [], None
    for line in run.splitlines():
        text = line.strip()
        if current is None and text.startswith('remediation "'):
            current = text
        elif current is not None:
            current += "\n" + text
        if current is not None and not current.rstrip().endswith("\\"):
            out.append(current)
            current = None
    return out


class LaneFailuresCarryTheBlock(unittest.TestCase):
    def test_every_lane_step_with_an_error_calls_the_helper(self):
        for workflow, names in LANES.items():
            found = steps(workflow)
            for name in names:
                with self.subTest(workflow=workflow, step=name):
                    run = found[name]
                    self.assertIn("::error::", run)
                    self.assertIn('scripts/remediation.sh"', run, "the step sources the shared helper")
                    self.assertTrue(calls(run), "the step calls `remediation`")

    def test_every_jepsen_lane_error_is_followed_by_a_block(self):
        run = "\n".join(steps("jepsen.yml").values())
        errors = [l for l in run.splitlines() if "::error::Jepsen" in l and " exit $rc" in l]
        self.assertEqual(len(errors), 6, "the six Jepsen lanes (harness, everysecond, snapshot, HTTP, write-skew, negative control)")
        self.assertEqual(run.count('remediation "Jepsen nightly"'), 4)
        self.assertEqual(run.count('remediation "Jepsen write-skew probe"'), 1)
        self.assertEqual(run.count('remediation "Jepsen negative control"'), 1)

    def test_each_call_run_as_written_prints_all_four_parts(self):
        for workflow in LANES:
            for name, run in steps(workflow).items():
                for call in calls(run):
                    with self.subTest(workflow=workflow, step=name, call=call[:40]):
                        done = subprocess.run(
                            ["bash", "-c", f'. "{ROOT}/scripts/remediation.sh"; {call}'],
                            capture_output=True, text=True,
                        )
                        self.assertEqual(done.returncode, 0, done.stderr)
                        for part in ("Why it is a rule:", "How to fix:", "Escalate when:", "All gates:"):
                            self.assertIn(part, done.stderr)


if __name__ == "__main__":
    unittest.main()
