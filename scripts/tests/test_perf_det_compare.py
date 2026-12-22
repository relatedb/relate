import unittest

from perf_det_fixtures import SCRIPTS, query, report, run_script


def compare(cmd, base, head):
    return run_script("perf_det_compare.py", [cmd], [base, head])


class Compare(unittest.TestCase):
    def test_equal_counts_pass_the_improvement_check(self):
        self.assertEqual(compare("improvement-only", report(), report())[0], 0)

    def test_a_drop_is_an_improvement_and_passes(self):
        code, out = compare("improvement-only", report(), report(query(allocs=99)))
        self.assertEqual(code, 0)
        self.assertIn("improvement", out)

    def test_one_regressed_metric_refuses_even_beside_an_improvement(self):
        code, out = compare("improvement-only", report(), report(query(allocs=50, alloc_bytes=5001)))
        self.assertEqual(code, 1)
        self.assertIn("alloc_bytes", out)

    def test_a_single_extra_allocation_is_a_regression(self):
        self.assertEqual(compare("improvement-only", report(), report(query(db_hits=11)))[0], 1)

    def test_report_mode_never_fails_on_a_count(self):
        self.assertEqual(compare("report", report(), report(query(allocs=1000)))[0], 0)

    def test_other_platform_build_or_changed_query_is_not_comparable(self):
        self.assertEqual(compare("improvement-only", report(), report(os="macos"))[0], 2)
        self.assertEqual(compare("improvement-only", report(), report(build="debug"))[0], 2)
        self.assertEqual(compare("report", report(), report(query(query_sha256="bb")))[0], 2)

    def test_a_changed_row_count_is_never_an_improvement(self):
        # Fewer rows with fewer allocations is a changed answer, not a win.
        code, out = compare("improvement-only", report(), report(query(rows=0, allocs=1)))
        self.assertEqual(code, 2)
        self.assertIn("row count changed", out)

    def test_a_report_missing_a_comparability_key_is_not_comparable(self):
        truncated = report()
        del truncated["build"]
        code, out = compare("improvement-only", report(), truncated)
        self.assertEqual(code, 2)
        self.assertIn("'build'", out)

    def test_a_repeated_query_id_is_not_comparable(self):
        dup = report(query(), query(allocs=1))
        code, out = compare("improvement-only", report(), dup)
        self.assertEqual(code, 2)
        self.assertIn("twice", out)

    def test_a_corrupt_report_is_refused_the_same_way_in_both_scripts(self):
        code, out = compare("report", report(), "{not json")
        self.assertEqual((code, "not valid JSON" in out), (2, True))

    def test_a_query_entry_missing_a_field_is_not_comparable(self):
        bad = report()
        del bad["queries"][0]["allocs"]
        code, out = compare("report", report(), bad)
        self.assertEqual((code, "no ['allocs']" in out), (2, True))

    def test_an_unknown_command_is_a_usage_error(self):
        self.assertEqual(compare("freeze", report(), report())[0], 2)


def gate(baseline, head, base=None, base_baseline=None, approved=False):
    """Run the gate in-process; `approved` stands for the label_approval verdict
    (maintainer, not the author, after the push), asked only when needed."""
    import contextlib
    import io
    import json
    import sys
    import tempfile
    from pathlib import Path
    from unittest import mock

    sys.path.insert(0, str(SCRIPTS))
    import perf_det_compare as pdc

    verdict = mock.Mock(return_value=approved)
    with tempfile.TemporaryDirectory() as d:
        def write(name, doc):
            Path(d, name).write_text(json.dumps(doc))
            return str(Path(d, name))

        argv = ["gate", write("baseline", baseline), write("head", head)]
        if base is not None:
            argv += ["--base", write("base", base)]
        if base_baseline is not None:
            argv += ["--base-baseline", write("base_baseline", base_baseline)]
        argv += ["--approval-repo", "o/r", "--approval-pr", "5"]
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(pdc.label_approval, "approval_verdict", verdict), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = pdc.main(argv)
    gate.verdict = verdict
    return code, out.getvalue() + err.getvalue()


class Gate(unittest.TestCase):
    """The per-PR gate (ADR-0992 decision 6): two-sided, threshold zero."""

    def test_control_equal_counts_pass(self):
        self.assertEqual(gate(report(), report())[0], 0)

    def test_seeded_one_extra_allocation_reads_red_with_the_remediation_block(self):
        code, out = gate(report(), report(query(allocs=101)))
        self.assertEqual(code, 1)
        for needle in ("ROSE", "q1", "allocs", "+1", "Why it is a rule:", "How to fix:", "Escalate when:", "ADR-0992"):
            self.assertIn(needle, out)

    def test_each_metric_is_gated_by_itself(self):
        for metric in ("allocs", "alloc_bytes", "db_hits"):
            self.assertEqual(gate(report(), report(query(**{metric: query()[metric] + 1})))[0], 1, metric)

    def test_a_drop_also_fails_until_the_baseline_is_re_frozen(self):
        code, out = gate(report(), report(query(allocs=99)))
        self.assertEqual(code, 1)
        self.assertIn("DROPPED", out)
        self.assertIn("perf-det-freeze", out)

    def test_a_base_that_already_differs_is_named_as_drift_not_the_prs_change(self):
        code, out = gate(report(), report(query(allocs=101)), base=report(query(allocs=101)))
        self.assertEqual(code, 1)
        self.assertIn("BASE of this pull request already differs", out)
        self.assertIn("runner image", out)

    def test_a_head_that_matches_the_baseline_passes_even_when_the_base_drifted(self):
        # The pull request that repairs the drift.
        self.assertEqual(gate(report(), report(), base=report(query(allocs=101)))[0], 0)

    def test_a_hand_edited_worse_baseline_needs_the_approval(self):
        worse = report(query(allocs=150))
        code, out = gate(worse, worse, base_baseline=report())
        self.assertEqual(code, 1)
        self.assertIn("perf-det-regression-approved", out)
        self.assertEqual(gate(worse, worse, base_baseline=report(), approved=True)[0], 0)
        gate.verdict.assert_called_once_with("o/r", 5, "perf-det-regression-approved")

    def test_a_self_applied_or_stale_label_is_refused_because_the_verdict_is_what_counts(self):
        # label_approval answers no for the author's own label and for a label from before the push
        # (its own tests); the gate must obey that no, whatever label names are on the PR.
        worse = report(query(allocs=150))
        code, out = gate(worse, worse, base_baseline=report(), approved=False)
        self.assertEqual(code, 1)
        self.assertIn("AFTER your last push", out)

    def test_the_approval_is_not_asked_when_nothing_got_worse(self):
        gate(report(), report(), base_baseline=report())
        gate.verdict.assert_not_called()

    def test_a_hand_edited_better_baseline_is_not_an_approval_matter(self):
        better = report(query(allocs=50))
        self.assertEqual(gate(better, better, base_baseline=report())[0], 0)

    def test_other_platform_or_build_is_not_comparable_and_says_what_to_do(self):
        code, out = gate(report(), report(os="macos"))
        self.assertEqual(code, 2)
        self.assertIn("How to fix:", out)


if __name__ == "__main__":
    unittest.main()
