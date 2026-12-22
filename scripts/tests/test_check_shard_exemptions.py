#!/usr/bin/env python3
"""scripts/check_shard_exemptions.py: the exemption data file only shrinks, the
table cannot come back as code in the bats file, and the check is a separate
base-run script."""

import contextlib
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from script_loader import ROOT, load

check = load("check_shard_exemptions", ROOT / "scripts" / "check_shard_exemptions.py")
PR = ["--repo", "o/r", "--pr", "7"]


def table(*names):
    return "# header\n\n" + "".join(f"{n} -> a lane\n" for n in names)


def run(base, head, bats="@test \"x\" { true; }\n", approved=False, extra=PR, head_exists=True):
    d = Path(tempfile.mkdtemp())
    (d / "base.txt").write_text(base)
    if head_exists:
        (d / "head.txt").write_text(head)
    (d / "t.bats").write_text(bats)
    argv = ["--base-file", str(d / "base.txt"), "--head-file", str(d / "head.txt"), "--bats-file", str(d / "t.bats"), *extra]
    with mock.patch.object(check.label_approval, "approval_verdict", return_value=approved) as verdict:
        return check.main(argv), verdict


class Shrink(unittest.TestCase):
    def test_an_unchanged_or_smaller_table_passes_without_asking_for_approval(self):
        rc, verdict = run(table("a", "b"), table("a"))
        self.assertEqual(rc, 0)
        verdict.assert_not_called()

    def test_a_new_data_line_fails_without_the_label(self):
        self.assertEqual(run(table("a"), table("a", "new"))[0], 1)

    def test_a_new_data_line_passes_with_a_maintainers_label(self):
        rc, verdict = run(table("a"), table("a", "new"), approved=True)
        self.assertEqual(rc, 0)
        verdict.assert_called_once_with("o/r", 7, "shard-exemption-approved")

    def test_no_pull_request_context_fails_closed(self):
        self.assertEqual(run(table("a"), table("a", "new"), approved=True, extra=[])[0], 1)

    def test_the_table_coming_back_as_code_in_the_bats_file_fails(self):
        for bats in ('EXEMPTED="\nsneaky -> x\n"\n', 'printf -v EXEMPTED "%s" x\n', "mapfile -t EXEMPTED < f\n", "# EXEMPTED\n"):
            with self.subTest(bats=bats), self.assertRaises(SystemExit):
                run(table("a"), table("a"), bats=bats, approved=True)

    def test_a_missing_data_file_is_an_error_not_a_shrink(self):
        with self.assertRaises(SystemExit):
            run(table("a"), "", head_exists=False)

    def test_a_malformed_data_line_is_an_error(self):
        with self.assertRaises(SystemExit):
            run(table("a"), table("a") + "sneaky no arrow here\n")

    def test_comments_and_blank_lines_are_not_entries(self):
        self.assertEqual(run(table("a"), table("a") + "# b -> a lane\n\n")[0], 0)

    def test_the_failure_prints_why_how_and_escalation(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            run(table("a"), table("a", "new"))
        for part in ("shard exemption table", "Why it is a rule", "How to fix", "Escalate when", "shard-exemption-approved", "shard-exemptions.txt"):
            self.assertIn(part, err.getvalue())


class Repo(unittest.TestCase):
    def test_the_shipped_files_pass_against_themselves(self):
        data = ROOT / ".github/scripts/tests/shard-exemptions.txt"
        bats = ROOT / ".github/scripts/tests/test-shard-coverage.bats"
        self.assertEqual(check.main(["--base-file", str(data), "--head-file", str(data), "--bats-file", str(bats)]), 0)

    def test_the_workflow_runs_the_checker_from_the_base_copy(self):
        wf = (ROOT / ".github/workflows/review-scripts-test.yml").read_text()
        self.assertIn("git archive HEAD^1 scripts", wf)
        self.assertIn('"$gate/scripts/check_shard_exemptions.py"', wf)
        self.assertNotIn("python3 scripts/check_shard_exemptions.py", wf)


if __name__ == "__main__":
    unittest.main()
