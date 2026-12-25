#!/usr/bin/env python3
"""Tests for scripts/cadence_red_streak.py: a scheduled job red for STREAK runs
gets one issue (filed, then commented on), a green run closes it, skipped and
cancelled runs carry no verdict, and the issue names the failing step and the
gate rows behind it."""

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

alert = load("cadence_red_streak", ROOT / "scripts" / "cadence_red_streak.py")

GATES = """| Gate | Status | Checks | Runs | CI time | Local | Fix | ADR |
| --- | --- | --- | --- | --- | --- | --- | --- |
| wasm host-stack budget | live | x | y | z | l | f | [0982](../adr/0982-x.md) |
| wasm dead-module latch | live | x | y | z | l | f | [0982](../adr/0982-x.md) |
| Other gate | live | x | y | z | l | f | none |
"""


def tree() -> Path:
    root = Path(tempfile.mkdtemp())
    (root / ".github/workflows").mkdir(parents=True)
    (root / ".github/workflows/cad.yml").write_text("on:\n  schedule:\n    - cron: '0 * * * *'\njobs: {}\n")
    (root / ".github/workflows/pr.yml").write_text("on:\n  pull_request:\njobs: {}\n")
    (root / "docs/testing").mkdir(parents=True)
    (root / "docs/testing/verification-gates.md").write_text(GATES)
    return root


class FakeGh:
    """`gh` over canned runs: `conclusions` is the job's runs, newest first."""

    def __init__(self, conclusions, open_issue=None, log=None, reported=None, extra_issues=()):
        self.log = log
        self.reported = reported  # newest run id the open issue already reports
        self.commenter = "github-actions"  # who wrote the comment that carries it
        self.extra_issues = list(extra_issues)
        self.calls = []
        self.conclusions = conclusions
        self.open_issue = open_issue
        self.writes = []

    def __call__(self, args):
        self.calls.append(args)
        if args[0] == "api" and args[-1].endswith("/logs"):
            if self.log is None:
                raise subprocess.CalledProcessError(1, args, stderr="gh: Not Found (HTTP 404)")
            return self.log
        if args[0] == "api" and "/workflows/" in args[1]:
            runs = [{"id": 100 - i} for i in range(len(self.conclusions))]
            return json.dumps({"workflow_runs": runs})
        if args[0] == "api" and "/jobs" in args[1]:
            run_id = int(args[1].split("/runs/")[1].split("/")[0])
            conclusion = self.conclusions[100 - run_id]
            steps = [
                {"name": "Browser smoke", "conclusion": "failure" if conclusion == "failure" else "success"},
                {"name": "WASM host-stack budget (ADR-0982)", "conclusion": "skipped" if conclusion == "failure" else "success"},
                {"name": "WASM dead-module latch (ADR-0982)", "conclusion": "skipped" if conclusion == "failure" else "success"},
            ]
            job = {"name": "WASM full", "id": 5000 + run_id, "conclusion": conclusion, "html_url": f"https://x/{run_id}", "steps": steps}
            return json.dumps({"jobs": [job]})
        if args[:2] == ["issue", "list"]:
            title = "Cadence red streak: cad.yml / WASM full"
            own = [{"number": self.open_issue, "title": title}] if self.open_issue else []
            return json.dumps(own + self.extra_issues)
        if args[:2] == ["issue", "view"]:
            marker = f"text\n<!-- cadence-red-streak newest-run={self.reported} -->" if self.reported else "text"
            comments = [{"author": {"login": self.commenter}, "body": marker}] if self.reported else []
            return json.dumps({"author": {"login": "app/github-actions"}, "body": "text", "comments": comments})
        self.writes.append(args)
        return ""


def run(conclusions, open_issue=None, log=None, **kw):
    gh = FakeGh(conclusions, open_issue, log, **kw)
    said = alert.alert(gh, "o/r", tree())
    return gh.writes, said


def hourly_tree() -> Path:
    root = tree()
    (root / ".github/workflows/ci.yml").write_text("on:\n  schedule:\n    - cron: '7 * * * *'\njobs: {}\n")
    return root


class FirstRedWorkflow(unittest.TestCase):
    """ADR-1029: the hourly ci.yml run on main alerts on its first red; the
    cadence workflows keep three."""

    def run_ci(self, conclusions, **kw):
        gh = FakeGh(conclusions)
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml", **kw)
        return gh.writes, said

    def test_one_red_files_for_the_hourly_main_run(self):
        writes, said = self.run_ci(["failure", "success"])
        self.assertEqual(sum(1 for w in writes if w[:2] == ["issue", "create"]), 1)
        self.assertIn("ci.yml", said[0])

    def test_one_red_does_not_file_for_a_cadence_workflow(self):
        gh = FakeGh(["failure", "success"])
        alert.alert(gh, "o/r", hourly_tree(), only="cad.yml")
        self.assertEqual([w for w in gh.writes if w[:2] == ["issue", "create"]], [])

    def test_only_judges_the_named_workflow(self):
        gh = FakeGh(["failure"] * 3)
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml")
        self.assertTrue(all("ci.yml" in line for line in said))

    def test_the_current_run_in_progress_is_read_first(self):
        class Gh(FakeGh):
            def __call__(self, args):
                if args[0] == "api" and args[1].endswith("/runs/555"):
                    return json.dumps({"id": 555})
                if args[0] == "api" and args[1].endswith("/runs/555/jobs?per_page=100"):
                    job = {"name": "CI gate", "id": 1, "conclusion": "failure", "html_url": "https://x/555", "steps": []}
                    return json.dumps({"jobs": [job]})
                return super().__call__(args)

        gh = Gh(["success"])
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml", current_run=555)
        self.assertTrue(any("CI gate" in line and "filed" in line for line in said), said)

    def test_a_skipped_hourly_run_ends_no_streak_and_files_nothing(self):
        writes, said = self.run_ci(["skipped", "success"])
        self.assertEqual([w for w in writes if w[:2] == ["issue", "create"]], [])


class RedStreak(unittest.TestCase):
    def test_only_workflows_with_a_schedule_are_read(self):
        self.assertEqual(alert.scheduled_workflows(tree()), ["cad.yml"])

    def test_three_reds_file_one_issue_naming_the_step_and_the_gate_rows(self):
        writes, _ = run(["failure"] * 3 + ["success"])
        self.assertEqual(len(writes), 1)
        self.assertEqual(writes[0][:4], ["issue", "create", "--title", "Cadence red streak: cad.yml / WASM full"])
        text = writes[0][5]
        self.assertIn("failing step: `Browser smoke`", text)
        self.assertIn("`WASM host-stack budget (ADR-0982)`", text)
        self.assertIn("**wasm host-stack budget**", text)
        self.assertIn("**wasm dead-module latch**", text)
        self.assertNotIn("Other gate", text)

    def test_the_issue_quotes_the_first_error_lines_of_the_log(self):
        log = "\n".join(
            ["2026-12-20T01:00:00.1Z compiling x"]
            + [f"2026-12-20T01:00:0{i}.0Z error: could not determine which binary to run #{i}" for i in range(9)]
            + ["2026-12-20T01:00:30.0Z ##[error]Process completed with exit code 101."]
        )
        text = run(["failure"] * 3, log=log)[0][0][5]
        self.assertIn("error: could not determine which binary to run #0", text)
        self.assertIn("run #7", text)
        self.assertNotIn("run #8", text)  # bounded to EXCERPT_LINES
        self.assertNotIn("##[error]Process", text)
        self.assertNotIn("2026-12-20T", text)  # timestamps stripped
        self.assertNotIn("compiling x", text)

    def test_a_log_with_no_error_line_says_so(self):
        text = run(["failure"] * 3, log="2026-12-20T01:00:00Z all fine\n")[0][0][5]
        self.assertIn("the log has no ##[error]", text)

    def test_a_gone_log_is_said_not_left_blank(self):
        text = run(["failure"] * 3)[0][0][5]
        self.assertIn("the job log is not available: gh: Not Found (HTTP 404)", text)

    def test_a_fence_in_the_log_cannot_break_out_of_the_quote(self):
        fence = "\x60" * 3
        text = run(["failure"] * 3, log=f"error: {fence}evil{fence}\n")[0][0][5]
        self.assertEqual(text.count(fence), 2)

    def test_two_reds_file_nothing(self):
        self.assertEqual(run(["failure", "failure", "success"])[0], [])

    def test_a_green_in_the_middle_ends_the_streak(self):
        self.assertEqual(run(["failure", "failure", "success", "failure", "failure"])[0], [])

    def test_an_open_issue_gets_a_comment_not_a_second_issue(self):
        writes, _ = run(["failure"] * 4, open_issue=7)
        self.assertEqual([w[:3] for w in writes], [["issue", "comment", "7"]])

    def test_skipped_and_cancelled_runs_carry_no_verdict(self):
        writes, _ = run(["failure", "skipped", "failure", "cancelled", "failure"])
        self.assertEqual(len(writes), 1)
        writes, _ = run(["failure", "failure", "skipped", "success", "failure"])
        self.assertEqual(writes, [])

    def test_the_next_green_closes_the_open_issue(self):
        writes, said = run(["success", "failure", "failure", "failure"], open_issue=7)
        self.assertEqual([w[:3] for w in writes], [["issue", "close", "7"]])
        self.assertIn("closed #7", said[0])

    def test_green_with_no_open_issue_writes_nothing(self):
        self.assertEqual(run(["success"] * 3)[0], [])

    def test_a_red_job_with_an_issue_but_under_the_streak_stays_open(self):
        self.assertEqual(run(["failure", "success"], open_issue=7)[0], [])

    def test_an_unchanged_newest_run_posts_nothing_again(self):
        # the alert runs daily; a streak whose newest red run the issue already
        # reports is not repeated (run ids count down from 100: newest is 100)
        writes, said = run(["failure"] * 4, open_issue=7, reported=100)
        self.assertEqual(writes, [])
        self.assertIn("already reports run 100", said[0])

    def test_a_marker_from_anyone_but_the_automation_is_not_trusted(self):
        gh = FakeGh(["failure"] * 4, open_issue=7, reported=100)
        gh.commenter = "someone-else"
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w[:3] for w in gh.writes], [["issue", "comment", "7"]])

    def test_an_issue_someone_else_filed_under_the_title_is_not_trusted_either(self):
        class Forged(FakeGh):
            def __call__(self, args):
                if args[:2] == ["issue", "view"]:
                    marker = "<!-- cadence-red-streak newest-run=100 -->"
                    return json.dumps({"author": {"login": "someone-else"}, "body": marker, "comments": []})
                return super().__call__(args)

        gh = Forged(["failure"] * 4, open_issue=7)
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w[:3] for w in gh.writes], [["issue", "comment", "7"]])

    def test_an_unchanged_run_does_not_fetch_the_log(self):
        gh = FakeGh(["failure"] * 4, open_issue=7, reported=100)
        alert.alert(gh, "o/r", tree())
        self.assertFalse(any(c[-1].endswith("/logs") for c in gh.calls if c[0] == "api"))

    def test_a_new_red_run_posts_a_comment_with_its_marker(self):
        writes, _ = run(["failure"] * 4, open_issue=7, reported=99)
        self.assertEqual([w[:3] for w in writes], [["issue", "comment", "7"]])
        self.assertIn("<!-- cadence-red-streak newest-run=100 -->", writes[0][4])

    def test_the_log_is_fetched_allowing_escapes_and_stripped_of_them(self):
        log = (
            "2026-12-24T03:00:00.0000000Z \x1b[36;1mcargo deny check\x1b[0m\n"
            "2026-12-24T03:00:01.0000000Z \x1b[31;1merror[vulnerability]\x1b[0m: RUSTSEC-2026-0001 in foo\n"
            "2026-12-24T03:00:02.0000000Z \x1b]0;title\x07FAILED: advisories\n"
        )
        gh = FakeGh(["failure"] * 3, log=log)
        alert.alert(gh, "o/r", tree())
        fetch = next(c for c in gh.calls if c[-1].endswith("/logs"))
        self.assertIn("--allow-escape-sequences", fetch)
        text = next(w for w in gh.writes if w[:2] == ["issue", "create"])[5]
        self.assertIn("error[vulnerability]: RUSTSEC-2026-0001 in foo", text)
        self.assertIn("FAILED: advisories", text)
        self.assertNotIn("\x1b", text)

    def excerpt_of(self, fixture):
        log = (ROOT / "scripts/tests/fixtures/cadence-logs" / fixture).read_text()
        gh = FakeGh(["failure"] * 3, log=log)
        alert.alert(gh, "o/r", tree())
        return next(w for w in gh.writes if w[:2] == ["issue", "create"])[5]

    def test_a_windows_stack_overflow_log_names_the_overflow_and_the_status(self):
        # relate-bolt on windows-latest, 2026-12-25: bash reports the crash as exit 127
        text = self.excerpt_of("windows-stack-overflow.log")
        self.assertIn("has overflowed its stack", text)
        self.assertIn("STATUS_STACK_OVERFLOW", text)
        self.assertIn("Process completed with exit code 127", text)

    def test_a_windows_connection_reset_log_names_the_reset(self):
        # the same suite on 2026-12-24: a test panicked on an unwrapped reset
        text = self.excerpt_of("windows-connection-reset.log")
        self.assertIn("panicked at surfaces\\relate-bolt\\src\\websocket_tests.rs:37:38", text)
        self.assertIn("kind: ConnectionReset", text)

    def test_an_open_issue_of_a_workflow_with_no_schedule_any_more_is_closed_and_says_so(self):
        gone = {"number": 9, "title": "Cadence red streak: pr.yml / old job"}
        gh = FakeGh(["success"], extra_issues=[gone])
        said = alert.alert(gh, "o/r", tree())  # tree(): pr.yml has no schedule
        close = [w for w in gh.writes if w[:3] == ["issue", "close", "9"]]
        self.assertEqual(len(close), 1)
        self.assertIn("no longer declares a `schedule:`", close[0][4])
        self.assertTrue(any("closed #9" in line for line in said))
        # its old runs are never read as a streak
        self.assertFalse(any("/workflows/pr.yml/" in c[1] for c in gh.calls if c[0] == "api"))

    def test_an_issue_of_a_workflow_that_still_has_a_schedule_is_left_to_its_streak(self):
        keep = {"number": 8, "title": "Cadence red streak: cad.yml / other job"}
        gh = FakeGh(["failure", "success"], extra_issues=[keep])
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w for w in gh.writes if w[:3] == ["issue", "close", "8"]], [])

    def test_the_streak_constant_is_three(self):
        self.assertEqual(alert.STREAK, 3)


if __name__ == "__main__":
    unittest.main()
