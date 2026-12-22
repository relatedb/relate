#!/usr/bin/env python3
"""scripts/check_links.py: a timeout warns, every other failed link fails.

The verdict is tested on lychee's JSON report shapes (recorded from lychee
0.18.1) and the whole script on a stub `lychee` that prints a report and
exits as lychee does: 0 clean, 2 failed links, 1 anything else.
"""
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

import check_links  # noqa: E402

TIMEOUT = {"url": "https://slow.example/", "status": {"text": "Timeout"}}
NOT_FOUND = {"url": "https://gone.example/x", "status": {"text": "Network error", "code": 404}}
DNS = {"url": "https://nohost.example/", "status": {"text": "Network error"}}


def report(*entries, timeouts=0):
    errors = [e for e in entries if e["status"]["text"] != "Timeout"]
    return {
        "total": 5,
        "successful": 5 - len(entries),
        "unknown": 0,
        "timeouts": timeouts or sum(1 for e in entries if e["status"]["text"] == "Timeout"),
        "errors": len(errors),
        "error_map": {"README.md": list(entries)} if entries else {},
    }


class Verdict(unittest.TestCase):
    def test_clean_run_passes(self):
        self.assertEqual(check_links.verdict(0, report()), (True, []))

    def test_a_timeout_alone_warns_and_passes(self):
        ok, lines = check_links.verdict(2, report(TIMEOUT))
        self.assertTrue(ok)
        self.assertEqual(len(lines), 1)
        self.assertIn("::warning::https://slow.example/ timed out", lines[0])

    def test_a_404_fails(self):
        ok, lines = check_links.verdict(2, report(NOT_FOUND))
        self.assertFalse(ok)
        self.assertIn("https://gone.example/x -> Network error (404)", lines[0])

    def test_a_dns_failure_fails(self):
        ok, _ = check_links.verdict(2, report(DNS))
        self.assertFalse(ok)

    def test_a_timeout_beside_a_404_still_fails_and_lists_both(self):
        ok, lines = check_links.verdict(2, report(TIMEOUT, NOT_FOUND))
        self.assertFalse(ok)
        self.assertEqual(len(lines), 2)

    def test_counters_that_disagree_with_the_map_fail(self):
        broken = report(TIMEOUT)
        broken["errors"] = 1  # a failed link the map does not show
        ok, lines = check_links.verdict(2, broken)
        self.assertFalse(ok)
        self.assertIn("not trusting it", lines[-1])

    def test_an_unknown_status_fails(self):
        broken = report(TIMEOUT)
        broken["unknown"] = 1
        self.assertFalse(check_links.verdict(2, broken)[0])

    def test_an_exit_other_than_0_or_2_fails(self):
        self.assertFalse(check_links.verdict(1, None)[0])
        self.assertFalse(check_links.verdict(2, None)[0])


class Script(unittest.TestCase):
    def run_with(self, code, payload):
        with tempfile.TemporaryDirectory() as tmp:
            stub = Path(tmp) / "lychee"
            body = payload if isinstance(payload, str) else json.dumps(payload)
            stub.write_text(f"#!/bin/sh\ncat <<'EOF'\n{body}\nEOF\nexit {code}\n")
            stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
            return subprocess.run(
                [sys.executable, str(ROOT / "check_links.py"), "README.md"],
                env={**os.environ, "LYCHEE_BIN": str(stub)},
                capture_output=True,
                text=True,
            )

    def test_timeouts_only_exits_0_with_the_warning_and_summary(self):
        run = self.run_with(2, report(TIMEOUT))
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("::warning::", run.stdout)
        self.assertIn("1 timed out (warnings)", run.stdout)

    def test_a_404_exits_1_with_the_remediation_block(self):
        run = self.run_with(2, report(NOT_FOUND))
        self.assertEqual(run.returncode, 1)
        for part in ("---- link check failed ----", "Why it is a rule:", "How to fix:", "Escalate when:"):
            self.assertIn(part, run.stderr)
        self.assertIn("never raise `timeout`", run.stderr)

    def test_an_unreadable_report_exits_1(self):
        run = self.run_with(2, "not json")
        self.assertEqual(run.returncode, 1)
        self.assertIn("without a readable link report", run.stderr)


if __name__ == "__main__":
    unittest.main()
