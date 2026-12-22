#!/usr/bin/env python3
"""scripts/ci-sample-resources.sh prints prefixed sample blocks at the interval,
appends them to the out file, and stops when killed."""

import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from script_loader import ROOT

SCRIPT = ROOT / "scripts" / "ci-sample-resources.sh"


class Sampler(unittest.TestCase):
    def test_it_samples_repeatedly_into_stdout_and_the_file_then_stops_when_killed(self):
        out = Path(tempfile.mkdtemp()) / "series.txt"
        proc = subprocess.Popen([str(SCRIPT), "1", str(out)], stdout=subprocess.PIPE, text=True)
        deadline = time.time() + 30
        while time.time() < deadline and (not out.exists() or out.read_text().count("sample: load") < 2):
            time.sleep(0.5)
        proc.terminate()
        stdout, _ = proc.communicate(timeout=10)
        self.assertGreaterEqual(stdout.count("sample: load"), 2, stdout)
        lines = [l for l in stdout.splitlines() if l]
        self.assertTrue(all(l.startswith("sample:") for l in lines), stdout)
        self.assertEqual(out.read_text().splitlines()[0], lines[0])

    def test_the_workflow_runs_it_around_the_differential_and_ships_the_series(self):
        wf = (ROOT / ".github/workflows/graph-examples-nightly.yml").read_text()
        self.assertIn("scripts/ci-sample-resources.sh 30", wf)
        self.assertIn("resource-samples.txt", wf)


if __name__ == "__main__":
    unittest.main()
