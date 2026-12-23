"""ci.yml's push-to-main lane and hourly run (ADR-1029): the structure the
decision rests on, pinned so an edit cannot quietly bring the full matrix back
onto every merge or make the hourly run cancellable."""
import unittest

import yaml
from script_loader import ROOT

WF = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
ON = WF.get("on", WF.get(True))
FIX = (
    "ADR-1029: a push to main runs the fast lane only (changes, Main compiles, Main guards with fmt); "
    "the full matrix runs hourly. Restore the structure, or write a new ADR; escalate to the human driver "
    "before changing what main re-checks."
)


class MainLane(unittest.TestCase):
    def test_the_workflow_has_an_hourly_schedule(self):
        crons = [s["cron"] for s in ON["schedule"]]
        self.assertEqual(len(crons), 1, FIX)
        minute, hour = crons[0].split()[:2]
        self.assertTrue(minute.isdigit() and hour == "*", f"not hourly: {crons[0]}\n{FIX}")

    def test_main_pushes_and_the_hourly_run_are_never_cancelled(self):
        c = WF["concurrency"]
        self.assertIn("github.sha", c["group"], FIX)  # a group per merge commit
        self.assertIn("'schedule'", c["group"], FIX)
        self.assertIn("schedule", str(c["cancel-in-progress"]), FIX)
        self.assertIn("refs/heads/main", str(c["cancel-in-progress"]), FIX)

    def test_guards_job_runs_fmt_and_the_lane_jobs_run_on_main_pushes(self):
        guards = WF["jobs"]["main-guards"]
        runs = "\n".join(s.get("run", "") for s in guards["steps"])
        self.assertIn("cargo fmt --all --check", runs, FIX)
        self.assertIn("cargo xtask check-guards", runs, FIX)
        for job in ("main-guards", "main-compiles"):
            self.assertIn("refs/heads/main", WF["jobs"][job]["if"], FIX)

    def test_changes_turns_every_code_lane_off_on_a_main_push(self):
        text = "\n".join(s.get("run", "") for s in WF["jobs"]["changes"]["steps"])
        self.assertIn('"${GITHUB_REF}" == "refs/heads/main"', text, FIX)
        self.assertIn('echo "full=false"', text, FIX)

    def test_the_alert_job_follows_the_gate_and_is_not_in_it(self):
        alert = WF["jobs"]["hourly-red-alert"]
        self.assertEqual(alert["needs"], ["changes", "ci-gate"], FIX)
        self.assertNotIn("hourly-red-alert", WF["jobs"]["ci-gate"]["needs"], FIX)
        self.assertIn("schedule", alert["if"], FIX)
        run = "\n".join(s.get("run", "") for s in alert["steps"])
        self.assertIn("--only ci.yml", run, FIX)
        self.assertIn("--current-run", run, FIX)

    def test_an_hourly_noop_reports_under_its_own_gate_name_and_skips_the_alert(self):
        self.assertIn("noop", WF["jobs"]["ci-gate"]["name"], FIX)
        self.assertIn("noop", WF["jobs"]["hourly-red-alert"]["if"], FIX)


if __name__ == "__main__":
    unittest.main()
