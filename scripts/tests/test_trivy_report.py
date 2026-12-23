#!/usr/bin/env python3
"""Tests for scripts/check_trivy_report.py: a Trivy report that inspected
nothing, or missed an expected target, must fail the check."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

ctr = load("check_trivy_report", ROOT / "scripts" / "check_trivy_report.py")

PRODUCT = {
    "Results": [
        {"Target": "bin/entrypoint", "Class": "lang-pkgs", "Type": "rustbinary"},
        {"Target": "bin/relate", "Class": "lang-pkgs", "Type": "rustbinary"},
    ]
}


class Coverage(unittest.TestCase):
    def test_a_report_with_every_expected_target_passes(self):
        self.assertEqual(ctr.check(PRODUCT, ["bin/relate", "bin/entrypoint"]), [])

    def test_a_report_with_no_results_inspected_nothing(self):
        for report in ({}, {"Results": None}, {"Results": []}):
            problems = ctr.check(report, ["bin/relate"])
            self.assertTrue(any("inspected nothing" in p for p in problems), report)

    def test_a_missing_expected_target_is_named(self):
        report = {"Results": [PRODUCT["Results"][1]]}
        self.assertEqual(
            ctr.check(report, ["bin/relate", "bin/entrypoint"]),
            ["expected target not in the report: bin/entrypoint"],
        )

    def test_the_summary_counts_vulnerabilities_per_target(self):
        report = {"Results": [{"Target": "bin/relate", "Type": "rustbinary", "Class": "lang-pkgs", "Vulnerabilities": [{}, {}]}]}
        self.assertIn("vulnerabilities=2", ctr.summary(report)[0])


class Command(unittest.TestCase):
    def run_check(self, report, *expect):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "r.json"
            path.write_text(json.dumps(report))
            args = [sys.executable, str(ROOT / "scripts" / "check_trivy_report.py"), str(path)]
            for want in expect:
                args += ["--expect", want]
            return subprocess.run(args, capture_output=True, text=True)

    def test_exit_status_follows_coverage(self):
        self.assertEqual(self.run_check(PRODUCT, "bin/relate").returncode, 0)
        run = self.run_check({"Results": []}, "bin/relate")
        self.assertEqual(run.returncode, 1)
        self.assertIn("inspected nothing", run.stderr)

    def test_an_expectation_is_required(self):
        self.assertNotEqual(self.run_check(PRODUCT).returncode, 0)


if __name__ == "__main__":
    unittest.main()
