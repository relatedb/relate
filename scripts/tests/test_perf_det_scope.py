#!/usr/bin/env python3
"""The perf-det path list and its one matcher (ADR-1053).

The list lives in .github/perf-det-paths.txt only. These tests pin that every
path the retired `paths:` filter armed still arms the check, that unrelated
paths do not, and that a diff that cannot be read fails instead of skipping."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

scope = load("perf_det_scope", ROOT / "scripts" / "perf_det_scope.py")
SCRIPT = ROOT / "scripts" / "perf_det_scope.py"
PATHS = ROOT / ".github" / "perf-det-paths.txt"

# One path for each pattern of the retired workflow `paths:` filter.
OLD_FILTER_SAMPLES = [
    "relate/relate/src/lib.rs",
    "relate/relate-executor/src/graph/mod.rs",
    "testing/relate-query-latency/src/bin/perf-det.rs",
    "testing/relate-test-support/src/lib.rs",
    "testing/relate-datasets/src/lib.rs",
    "scripts/perf_det_compare.py",
    "baselines/perf-det-linux-x86_64.json",
    ".github/workflows/perf-det.yml",
    ".github/actions/setup-rust-ci/action.yml",
    "rust-toolchain.toml",
    "Cargo.toml",
    "Cargo.lock",
]
UNRELATED = [
    "docs/adr/1053-x.md",
    "surfaces/relate-cli/src/main.rs",
    "README.md",
    "scripts/other.py",
    "baselines/query-latency-sf0.1.json",
    "sub/Cargo.toml",
    ".github/workflows/release.yml",
]


def sample_for(pattern: str) -> str:
    return pattern.replace("**", "x/y").replace("*", "x")


class Matcher(unittest.TestCase):
    def setUp(self):
        self.patterns = scope.load_patterns(PATHS)

    def test_every_pattern_in_the_file_arms_a_path_made_from_it(self):
        for p in self.patterns:
            self.assertTrue(scope.armed([sample_for(p)], self.patterns), p)

    def test_every_path_the_old_filter_armed_still_arms(self):
        for f in OLD_FILTER_SAMPLES:
            self.assertTrue(scope.armed([f], self.patterns), f)

    def test_the_path_list_file_arms_itself(self):
        self.assertTrue(scope.armed([".github/perf-det-paths.txt"], self.patterns))

    def test_unrelated_paths_do_not_arm(self):
        for f in UNRELATED:
            self.assertFalse(scope.armed([f], self.patterns), f)

    def test_one_armed_file_among_many_arms(self):
        self.assertTrue(scope.armed(["README.md", "docs/a.md", "Cargo.lock"], self.patterns))

    def test_single_star_stays_in_its_segment_and_double_star_crosses(self):
        self.assertFalse(scope.armed(["scripts/sub/perf_det_x.py"], ["scripts/perf_det_*"]))
        self.assertTrue(scope.armed(["relate/a/b/c.rs"], ["relate/**"]))

    def test_an_empty_list_is_refused_not_a_check_that_never_runs(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d, "p.txt")
            f.write_text("# only a comment\n\n")
            with self.assertRaises(ValueError):
                scope.load_patterns(f)


def run(*args, cwd=ROOT):
    return subprocess.run([sys.executable, str(SCRIPT), *args], capture_output=True, text=True, cwd=cwd, check=False)


class Cli(unittest.TestCase):
    def make_repo(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        root = Path(d.name)
        g = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *a], cwd=root, check=True, capture_output=True)
        g("init", "-q", "-b", "main")
        (root / "a.md").write_text("a")
        g("add", "."); g("commit", "-qm", "one")
        return root, g

    def test_an_armed_diff_prints_true_and_an_unarmed_one_false(self):
        root, g = self.make_repo()
        (root / "docs.md").write_text("x"); g("add", "."); g("commit", "-qm", "two")
        done = run("--range", "HEAD~1...HEAD", "--paths", str(PATHS), cwd=root)
        self.assertEqual((done.returncode, done.stdout.strip()), (0, "perf_det=false"))
        (root / "Cargo.lock").write_text("x"); g("add", "."); g("commit", "-qm", "three")
        done = run("--range", "HEAD~1...HEAD", "--paths", str(PATHS), cwd=root)
        self.assertEqual((done.returncode, done.stdout.strip()), (0, "perf_det=true"))

    def test_a_diff_that_cannot_be_read_fails_and_never_prints_false(self):
        root, _ = self.make_repo()
        done = run("--range", "nosuchref...HEAD", "--paths", str(PATHS), cwd=root)
        self.assertEqual(done.returncode, 2)
        self.assertNotIn("perf_det=false", done.stdout)
        self.assertIn("Escalate when:", done.stderr)

    def test_a_rename_out_of_an_armed_path_still_arms_the_check(self):
        root, g = self.make_repo()
        (root / "relate").mkdir()
        (root / "relate" / "x.rs").write_text("fn main() {}\n")
        g("add", "."); g("commit", "-qm", "two")
        g("mv", "relate/x.rs", "elsewhere.rs"); g("commit", "-qm", "three")
        done = run("--range", "HEAD~1...HEAD", "--paths", str(PATHS), cwd=root)
        self.assertEqual((done.returncode, done.stdout.strip()), (0, "perf_det=true"))

    def test_a_non_ascii_path_in_an_armed_directory_still_arms_the_check(self):
        root, g = self.make_repo()
        (root / "relate").mkdir()
        (root / "relate" / "größe.rs").write_text("fn main() {}\n")
        g("add", "."); g("commit", "-qm", "two")
        done = run("--range", "HEAD~1...HEAD", "--paths", str(PATHS), cwd=root)
        self.assertEqual((done.returncode, done.stdout.strip()), (0, "perf_det=true"))

    def test_an_empty_base_runs_the_check(self):
        done = run("--range", "...abc")
        self.assertEqual((done.returncode, done.stdout.strip()), (0, "perf_det=true"))

    def test_a_missing_path_file_fails(self):
        done = run("--range", "HEAD...HEAD", "--paths", "/nonexistent/paths.txt")
        self.assertEqual(done.returncode, 2)


if __name__ == "__main__":
    unittest.main()
