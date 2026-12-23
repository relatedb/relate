#!/usr/bin/env python3
"""loadtest_pair_inputs.py: pr, or base plus head, never both, never a short or
non-hex SHA; the script reads its values from the environment."""
import os
import subprocess
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import loadtest_pair_inputs as inputs  # noqa: E402

A = "a344a341f" + "0" * 31
B = "a7c007dab" + "1" * 31
SCRIPT = os.path.join(os.path.dirname(__file__), "..", "loadtest_pair_inputs.py")


def run(pr="", base="", head=""):
    env = {k: v for k, v in os.environ.items() if not k.startswith("PAIR_")}
    env.update(PAIR_PR=pr, PAIR_BASE=base, PAIR_HEAD=head)
    p = subprocess.run([sys.executable, SCRIPT], env=env, capture_output=True, text=True)
    return p.returncode, p.stdout


class PairInputs(unittest.TestCase):
    def test_a_pr_alone_is_the_pr_path(self):
        self.assertEqual(inputs.resolve("2534", "", ""), ("pr", None))

    def test_two_full_shas_are_the_sha_path(self):
        self.assertEqual(inputs.resolve("", A, B), ("sha", None))

    def test_pr_with_a_commit_is_refused(self):
        self.assertIsNone(inputs.resolve("2534", A, "")[0])
        self.assertIsNone(inputs.resolve("2534", A, B)[0])

    def test_nothing_is_refused(self):
        self.assertIsNone(inputs.resolve("", "", "")[0])

    def test_one_commit_alone_is_refused(self):
        self.assertIsNone(inputs.resolve("", A, "")[0])
        self.assertIsNone(inputs.resolve("", "", B)[0])

    def test_a_short_upper_case_or_non_hex_sha_is_refused(self):
        for bad in (A[:9], A.upper(), "g" * 40, A + "0", "main", "HEAD~1", A + "; id"):
            self.assertIsNone(inputs.resolve("", bad, B)[0], bad)
            self.assertIsNone(inputs.resolve("", A, bad)[0], bad)

    def test_a_non_numeric_pr_is_refused(self):
        for bad in ("12a", "-1", "1 2", "$(id)", "12345678"):
            self.assertIsNone(inputs.resolve(bad, "", "")[0], bad)

    def test_the_script_reads_the_environment_and_names_the_fix(self):
        self.assertEqual(run(base=A, head=B), (0, "mode=sha\n"))
        self.assertEqual(run(pr="7"), (0, "mode=pr\n"))
        code, out = run(pr="7", base=A, head=B)
        self.assertEqual(code, 1)
        self.assertIn("::error::", out)
        self.assertIn("not both", out)


if __name__ == "__main__":
    unittest.main()
