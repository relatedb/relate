"""scripts/ci_hourly_noop.py (ADR-1029): the hourly full run exits early only
when HEAD equals the commit of the last scheduled run that reached a verdict."""
import io
import json
import subprocess
import unittest
from contextlib import redirect_stderr, redirect_stdout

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


class ReadFailure(unittest.TestCase):
    """A transient API error must not be an alarm: the safe direction is to run everything."""

    def failing(self, times):
        calls = []

        def gh(args):
            calls.append(args)
            if len(calls) <= times:
                raise subprocess.CalledProcessError(1, args, stderr="HTTP 502")
            return json.dumps({"workflow_runs": [run("a", "success")]})

        return gh, calls

    def test_a_failing_read_is_retried_with_a_growing_pause_then_runs_everything_with_a_warning(self):
        gh, calls = self.failing(99)
        pauses = []
        result, warning = noop.decide(gh, "o/r", "a", sleep=pauses.append)
        self.assertFalse(result)
        self.assertEqual(len(calls), noop.READ_TRIES)
        self.assertEqual(pauses, [noop.READ_PAUSE_SECONDS, 2 * noop.READ_PAUSE_SECONDS])
        self.assertIn("running everything (noop=false)", warning)
        self.assertIn("CalledProcessError", warning)

    def test_a_read_that_recovers_gives_its_real_answer_and_no_warning(self):
        gh, calls = self.failing(2)
        self.assertEqual(noop.decide(gh, "o/r", "a", sleep=lambda _s: None), (True, None))
        self.assertEqual(len(calls), 3)

    def test_a_malformed_answer_is_a_read_failure_too(self):
        result, warning = noop.decide(lambda args: "not json", "o/r", "a", sleep=lambda _s: None)
        self.assertFalse(result)
        self.assertIn("JSONDecodeError", warning)

    def test_the_command_prints_an_explicit_noop_false_and_exits_zero_on_a_failing_detector(self):
        out, err = io.StringIO(), io.StringIO()
        original = (noop.real_gh, noop.time.sleep)
        noop.real_gh = lambda args: (_ for _ in ()).throw(subprocess.CalledProcessError(1, args))
        noop.time.sleep = lambda _s: None
        try:
            with redirect_stdout(out), redirect_stderr(err):
                rc = noop.main(["--repo", "o/r", "--sha", "a"])
        finally:
            noop.real_gh, noop.time.sleep = original
        self.assertEqual(rc, 0)
        self.assertEqual(out.getvalue(), "noop=false\n", "stdout is the GITHUB_OUTPUT line only")
        self.assertTrue(err.getvalue().startswith("::warning::"), err.getvalue())


if __name__ == "__main__":
    unittest.main()
