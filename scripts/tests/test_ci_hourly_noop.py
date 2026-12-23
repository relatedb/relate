"""scripts/ci_hourly_noop.py (ADR-1029): the hourly full run exits early only
when HEAD equals the commit of the last scheduled run that reached a verdict."""
import json
import unittest

from script_loader import ROOT, load

noop = load("ci_hourly_noop", ROOT / "scripts" / "ci_hourly_noop.py")


def gh_with(runs):
    return lambda args: json.dumps({"workflow_runs": runs})


def run(sha, conclusion):
    return {"head_sha": sha, "conclusion": conclusion}


class Noop(unittest.TestCase):
    def test_same_head_as_the_last_verdict_is_a_noop(self):
        self.assertTrue(noop.is_noop(gh_with([run("a", "success")]), "o/r", "a"))
        self.assertTrue(noop.is_noop(gh_with([run("a", "failure")]), "o/r", "a"))

    def test_a_new_head_runs(self):
        self.assertFalse(noop.is_noop(gh_with([run("a", "success")]), "o/r", "b"))

    def test_a_cancelled_or_skipped_run_proved_nothing(self):
        runs = [run("b", "cancelled"), run("b", "skipped"), run("a", "success")]
        self.assertFalse(noop.is_noop(gh_with(runs), "o/r", "b"))
        self.assertTrue(noop.is_noop(gh_with(runs), "o/r", "a"))

    def test_no_scheduled_history_runs(self):
        self.assertFalse(noop.is_noop(gh_with([]), "o/r", "a"))

    def test_the_newest_verdict_decides_not_an_older_one(self):
        self.assertFalse(noop.is_noop(gh_with([run("b", "success"), run("a", "success")]), "o/r", "a"))


if __name__ == "__main__":
    unittest.main()
