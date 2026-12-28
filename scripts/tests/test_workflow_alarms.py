#!/usr/bin/env python3
"""The alarms of the scheduled lanes stay loud: a crash is red or filed, never
a silent green. Each case evaluates the workflow's own `if:` expressions over a
planted step-outcome table (scripts/tests/workflow_expr.py), so a condition
weakened back to the silent form fails here (REL8-4478)."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from workflow_expr import holds, step_matching, workflow


class MetamorphicNightlyAlarm(unittest.TestCase):
    def setUp(self):
        self.steps = workflow("metamorphic-nightly.yml")["jobs"]["metamorphic"]["steps"]
        self.issue = step_matching(self.steps, "name", "Tracking issue")
        self.crash_red = step_matching(self.steps, "name", "Fail on a crashed rotating-seed lane")

    def lane(self, run, triage, report):
        """(issue filed, job red) for one night. `report` is the text of
        rotating-triage.txt, or None when the file does not exist. The run and
        triage steps are `continue-on-error`, so the job is still green when
        these conditions evaluate; the red step's own script is executed."""
        context = {"steps": {"pinned": {"outcome": "success"}, "rotating_run": {"outcome": run}, "rotating": {"outcome": triage}}}
        issue = holds(self.issue["if"], context)
        red = False
        if holds(self.crash_red["if"], context):
            with tempfile.TemporaryDirectory() as tmp:
                if report is not None:
                    (Path(tmp) / "rotating-triage.txt").write_text(report)
                done = subprocess.run(
                    ["bash", "-c", self.crash_red["run"]],
                    cwd=tmp,
                    env={**os.environ, "RUN_OUTCOME": run},
                    capture_output=True,
                )
            red = done.returncode != 0
        return (issue, red)

    def test_the_run_and_its_triage_are_separate_steps(self):
        run = step_matching(self.steps, "id", "rotating_run")
        triage = step_matching(self.steps, "id", "rotating")
        self.assertIn('metamorphic_oracle.py" run ', run["run"])
        self.assertIn('metamorphic_oracle.py" triage ', triage["run"])
        self.assertIn("triage", triage["run"])
        self.assertNotIn("triage", run["run"])

    def test_a_clean_night_files_nothing_and_stays_green(self):
        self.assertEqual(self.lane("success", "success", report=None), (False, False))

    def test_divergences_file_the_issue_and_stay_green(self):
        self.assertEqual(self.lane("success", "failure", report="DIVERGENCE x"), (True, False))

    def test_a_crash_of_the_run_files_the_issue_and_turns_the_job_red(self):
        self.assertEqual(self.lane("failure", "skipped", report=None), (True, True))

    def test_a_crash_of_the_triage_with_no_report_files_the_issue_and_turns_the_job_red(self):
        self.assertEqual(self.lane("success", "failure", report=None), (True, True))

    def test_a_crash_of_the_triage_that_left_an_empty_report_is_still_red(self):
        # tee creates the file before the triage can fail; hashFiles() of an
        # empty file is not '', which is the form that stayed green.
        self.assertEqual(self.lane("success", "failure", report=""), (True, True))

    def test_the_issue_body_says_so_when_there_is_no_report(self):
        self.assertIn("crashed", self.issue["run"])


class AdvisoryAlarm(unittest.TestCase):
    """The advisory scan's report job files its alarm when a scan job failed or
    was cancelled (a timed-out scan is cancelled, REL8-4478), on schedule only."""

    def setUp(self):
        job = workflow("dependency-advisories.yml")["jobs"]["report"]
        self.condition = job["if"]

    def files(self, job_status, event="schedule"):
        return holds(self.condition, {"github": {"event_name": event}}, job_status=job_status)

    def test_a_failed_or_cancelled_scheduled_scan_files_the_alarm(self):
        self.assertTrue(self.files("failure"))
        self.assertTrue(self.files("cancelled"))

    def test_a_green_scan_or_a_manual_run_files_nothing(self):
        self.assertFalse(self.files("success"))
        self.assertFalse(self.files("failure", event="workflow_dispatch"))
        self.assertFalse(self.files("cancelled", event="pull_request"))


class ConditionEvaluator(unittest.TestCase):
    CTX = {"steps": {"a": {"outcome": "failure"}}, "github": {"event_name": "schedule"}}

    def test_status_functions_and_the_implicit_success(self):
        self.assertTrue(holds("failure() && github.event_name == 'schedule'", self.CTX, job_status="failure"))
        self.assertFalse(holds("failure() && github.event_name == 'schedule'", self.CTX))
        self.assertFalse(holds("failure() && github.event_name == 'schedule'", self.CTX, job_status="cancelled"))
        self.assertTrue(holds("(failure() || cancelled()) && github.event_name == 'schedule'", self.CTX, job_status="cancelled"))
        self.assertTrue(holds("steps.a.outcome == 'failure'", self.CTX))
        self.assertFalse(holds("steps.a.outcome == 'failure'", self.CTX, job_status="failure"))
        self.assertTrue(holds("always()", self.CTX, job_status="failure"))
        self.assertTrue(holds("${{ !(steps.a.outcome != 'failure') }}", self.CTX))
        self.assertTrue(holds("!failure() && steps.a.outcome == 'failure'", self.CTX))

    def test_an_unknown_job_status_is_refused(self):
        with self.assertRaises(AssertionError):
            holds("always()", self.CTX, job_status="skipped")

    def test_an_unsupported_form_or_unplanted_name_is_refused(self):
        for bad in ("steps.a.outcome == 'failure' ^ 1", "contains('a', 'b')", "steps.missing.outcome == 'x'", "failure() == 'true'", "hashFiles('x.txt') == ''"):
            with self.assertRaises(AssertionError, msg=bad):
                holds(bad, self.CTX)


if __name__ == "__main__":
    unittest.main()
