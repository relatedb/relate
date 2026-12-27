"""The perf-det re-freeze (ADR-1006) over a fake `gh`: pull-request
validation, run selection, the improvement-only plan, the forged-artifact
case, and the digest and head checks of the commit step."""

import base64
import hashlib
import json
import tempfile
import unittest
from unittest import mock
from pathlib import Path

from perf_det_fixtures import SCRIPTS, query, report, run_script
import sys

sys.path.insert(0, str(SCRIPTS))
import perf_det_freeze as freeze  # noqa: E402

REPO = "org/repo"
SHA = "a" * 40


def pr(**over):
    doc = {"state": "open", "labels": [], "head": {"sha": SHA, "ref": "feat/x", "repo": {"full_name": REPO, "fork": False}}}
    doc.update(over)
    return doc


def job_row(**over):
    row = {"name": freeze.JOB, "conclusion": "success"}
    row.update(over)
    return row


def jobs_of(table):
    return lambda run_id: table.get(run_id, [])


def run_row(**over):
    row = {"id": 7, "head_sha": SHA, "event": "pull_request", "status": "completed", "conclusion": "success",
           "created_at": "2026-12-22T10:00:00Z"}
    row.update(over)
    return row


class FakeGh:
    """Answers the exact gh calls the freeze makes; records the writes."""

    def __init__(self, pull=None, runs=None, counts=None, jobs=None):
        self.pull = pull or pr()
        self.runs = [run_row()] if runs is None else runs
        self.jobs = {7: [job_row()]} if jobs is None else jobs  # run id -> jobs of that run
        self.counts = counts
        self.files = [{"filename": "relate/relate-executor/src/x.rs"}]
        self.writes = []  # (method, url, body)

    def __call__(self, args):
        if args[0] == "api" and "-X" in args:
            method, url = args[args.index("-X") + 1], args[args.index("-X") + 2]
            body = json.loads(Path(args[args.index("--input") + 1]).read_text())
            self.writes.append((method, url, body))
            if url.endswith("/git/blobs"):
                return json.dumps({"sha": "blob1"})
            if url.endswith("/git/trees"):
                return json.dumps({"sha": "tree2"})
            if url.endswith("/git/commits"):
                return json.dumps({"sha": "commit3"})
            return "{}"
        if args[0] == "api" and "--paginate" in args and args[3].endswith("/files?per_page=100"):
            return json.dumps([self.files])
        if args[0] == "api" and "/pulls/" in args[1]:
            return json.dumps(self.pull)
        if args[0] == "api" and "/actions/workflows/ci.yml/runs?" in args[1]:
            return json.dumps({"workflow_runs": self.runs})
        if args[0] == "api" and "/actions/runs/" in args[1] and "/jobs?" in args[1]:
            run_id = int(args[1].split("/actions/runs/")[1].split("/")[0])
            return json.dumps({"jobs": self.jobs.get(run_id, [])})
        if args[0] == "api" and "/git/commits/" in args[1]:
            return json.dumps({"tree": {"sha": "tree0"}})
        if args[:2] == ["run", "download"]:
            Path(args[args.index("-D") + 1], "head.json").write_text(json.dumps(self.counts))
            return ""
        raise AssertionError(f"unexpected gh call: {args}")


_KEEP = []  # the temporary directories live as long as the test process


def with_baseline(doc):
    d = tempfile.TemporaryDirectory()
    _KEEP.append(d)
    root = Path(d.name)
    (root / "baselines").mkdir()
    (root / "baselines" / "perf-det-linux-x86_64.json").write_text(freeze.normalise(doc))
    return d, root


def plan_for(counts, baseline=None, approval=lambda *_: False, **gh_over):
    d, root = with_baseline(baseline or report())
    out = Path(d.name) / "out"
    gh = FakeGh(counts=counts, **gh_over)
    return freeze.plan(REPO, 5, out, root, gh, approval), out, gh


class Validation(unittest.TestCase):
    def test_a_fork_is_refused(self):
        bad = pr(head={"sha": SHA, "ref": "x", "repo": {"full_name": "someone/repo", "fork": True}})
        with self.assertRaises(freeze.FreezeError) as cm:
            freeze.validate_pr(bad, REPO)
        self.assertIn("fork", str(cm.exception))
        self.assertIn("Escalate when:", str(cm.exception))

    def test_a_closed_pull_request_and_a_short_sha_are_refused(self):
        for bad in (pr(state="closed"), pr(head={"sha": "abc123", "ref": "x", "repo": {"full_name": REPO}})):
            with self.assertRaises(freeze.FreezeError):
                freeze.validate_pr(bad, REPO)

    def test_a_same_repository_head_is_accepted(self):
        self.assertEqual(freeze.validate_pr(pr(), REPO), (SHA, "feat/x"))


class Selection(unittest.TestCase):
    def test_the_job_name_is_the_one_ci_yml_gives_the_called_workflow(self):
        self.assertEqual(freeze.WORKFLOW, "ci.yml")
        self.assertEqual(freeze.JOB, "perf-det / Exact work counts")

    def test_no_run_for_the_exact_head_is_refused_naming_the_check(self):
        ok = {7: [job_row()]}
        for runs, table in (([], ok), ([run_row(head_sha="b" * 40)], ok), ([run_row(event="push")], ok),
                            ([run_row()], {7: [job_row(conclusion="failure")]}),
                            ([run_row()], {7: [job_row(name="Exact work counts")]}),
                            ([run_row()], {7: []})):
            with self.assertRaises(freeze.FreezeError) as cm:
                freeze.select_run(runs, SHA, jobs_of(table))
            self.assertIn("perf-det", str(cm.exception))

    def test_a_run_red_elsewhere_still_freezes_a_green_perf_det_job(self):
        self.assertEqual(freeze.select_run([run_row(conclusion="failure")], SHA, jobs_of({7: [job_row()]})).run_id, 7)

    def test_a_run_still_in_progress_with_a_finished_green_job_counts(self):
        self.assertEqual(freeze.select_run([run_row(status="in_progress", conclusion=None)], SHA, jobs_of({7: [job_row()]})).run_id, 7)

    def test_a_run_row_missing_a_field_is_a_typed_refusal_not_a_keyerror(self):
        for row in ({k: v for k, v in run_row().items() if k != "created_at"}, {k: v for k, v in run_row().items() if k != "id"}):
            with self.assertRaises(freeze.FreezeError):
                freeze.select_run([row], SHA, jobs_of({7: [job_row()]}))

    def test_the_newest_run_with_a_green_job_wins_and_a_red_newer_run_is_skipped(self):
        runs = [run_row(id=1), run_row(id=2, created_at="2026-12-22T11:00:00Z"), run_row(id=3, created_at="2026-12-22T09:00:00Z"),
                run_row(id=4, created_at="2026-12-22T12:00:00Z")]
        table = {1: [job_row()], 2: [job_row()], 3: [job_row()], 4: [job_row(conclusion="failure")]}
        self.assertEqual(freeze.select_run(runs, SHA, jobs_of(table)).run_id, 2)


def red_on_the_gate(**steps):
    """The perf-det job as GitHub reports it when only the gate step failed:
    every step green, the gate step red, the counts uploaded."""
    names = ("Measure the head", "Report", "Upload")
    conclusions = {**{n: "success" for n in names}, freeze.GATE_STEP: "failure", **steps}
    return job_row(conclusion="failure", steps=[{"name": n, "conclusion": c} for n, c in conclusions.items()])


class RedOnADrop(unittest.TestCase):
    """REL8-4433: the gate fails a pure count drop, so the job the freeze needs
    green is red; the freeze accepts that job only when the recomputed
    comparison proves the red was the drop."""

    def test_the_step_names_are_the_ones_perf_det_yml_declares(self):
        text = (SCRIPTS.parent / ".github" / "workflows" / "perf-det.yml").read_text()
        for name in (freeze.GATE_STEP, freeze.REPORT_ONLY_STEP):
            self.assertIn(f"- name: {name}\n", text)

    def test_the_job_github_reported_for_a_gate_red_run_is_selected(self):
        """The real jobs-API row of a perf-det job that failed only at the gate
        (the bite-proof run 51889507506): the step rows are what the selection reads."""
        job = json.loads((Path(__file__).parent / "fixtures" / "perf_det_gate_red_job.json").read_text())["job"]
        self.assertEqual(job["name"], freeze.JOB)
        self.assertTrue(freeze.red_only_on_the_gate(job))
        picked = freeze.select_run([run_row()], SHA, jobs_of({7: [job]}))
        self.assertEqual(picked, freeze.Selected(7, True))

    def test_a_job_red_only_on_a_pure_drop_is_planned(self):
        result, out, _ = plan_for(report(query(allocs=99)), jobs={7: [red_on_the_gate()]})
        self.assertFalse(result["regressed"])
        self.assertEqual(result["moves"], 1)
        self.assertTrue((out / "baseline.json").is_file())

    def test_a_red_job_whose_counts_rose_is_refused_even_with_only_the_gate_red(self):
        with self.assertRaises(freeze.FreezeError) as cm:
            plan_for(report(query(allocs=101)), jobs={7: [red_on_the_gate()]})
        self.assertIn("not a pure drop", str(cm.exception))

    def test_a_red_job_with_no_difference_is_refused(self):
        with self.assertRaises(freeze.FreezeError) as cm:
            plan_for(report(), jobs={7: [red_on_the_gate()]})
        self.assertIn("not a pure drop", str(cm.exception))

    def test_a_job_red_before_the_gate_is_never_accepted(self):
        for step in ("Measure the head", "Report", "Upload"):
            with self.assertRaises(freeze.FreezeError, msg=step):
                plan_for(report(query(allocs=99)), jobs={7: [red_on_the_gate(**{step: "failure"})]})

    def test_a_red_job_without_step_rows_is_refused(self):
        with self.assertRaises(freeze.FreezeError):
            plan_for(report(query(allocs=99)), jobs={7: [job_row(conclusion="failure")]})

    def test_a_green_job_still_wins_over_a_newer_red_one(self):
        runs = [run_row(id=1), run_row(id=2, created_at="2026-12-22T11:00:00Z")]
        table = {1: [job_row()], 2: [red_on_the_gate()]}
        self.assertEqual(freeze.select_run(runs, SHA, jobs_of(table)).run_id, 1)


class Plan(unittest.TestCase):
    def test_an_improvement_is_planned_and_normalised(self):
        result, out, _ = plan_for(report(query(allocs=99), started_unix=1))
        self.assertFalse(result["regressed"])
        self.assertEqual(result["moves"], 1)
        text = (out / "baseline.json").read_text()
        self.assertNotIn("started_unix", text)
        self.assertEqual(result["sha256"], hashlib.sha256(text.encode()).hexdigest())
        self.assertEqual(result["path"], "baselines/perf-det-linux-x86_64.json")

    def test_a_regression_is_flagged_and_the_label_is_read(self):
        result, _, _ = plan_for(report(query(allocs=101)))
        self.assertTrue(result["regressed"])
        self.assertFalse(result["approved"])
        approved, _, _ = plan_for(report(query(allocs=101)), approval=lambda repo, n, label: label == freeze.APPROVAL_LABEL)
        self.assertTrue(approved["approved"])

    def test_a_bare_label_on_the_pull_request_is_not_an_approval(self):
        # The verdict comes from label_approval (maintainer, not the author, after the push), never the label name.
        result, _, _ = plan_for(report(query(allocs=101)), pull=pr(labels=[{"name": freeze.APPROVAL_LABEL}]))
        self.assertFalse(result["approved"])

    def test_the_production_path_asks_label_approval_with_the_pr_and_the_label(self):
        # No injected approval: the default must be label_approval.approval_verdict.
        d, root = with_baseline(report())
        gh = FakeGh(counts=report(query(allocs=101)))
        with mock.patch.object(freeze.label_approval, "approval_verdict", return_value=False) as verdict:
            result = freeze.plan(REPO, 5, Path(d.name) / "out", root, gh)
        verdict.assert_called_once_with(REPO, 5, "perf-det-regression-approved")
        self.assertFalse(result["approved"])
        with mock.patch.object(freeze.label_approval, "approval_verdict", return_value=True):
            again = freeze.plan(REPO, 5, Path(d.name) / "out2", root, gh)
        self.assertTrue(again["approved"])

    def test_an_unreadable_approval_is_a_refusal_not_a_silent_no(self):
        def broken(*_):
            raise freeze.label_approval.ApprovalError("boom")

        with self.assertRaises(freeze.FreezeError) as cm:
            plan_for(report(query(allocs=101)), approval=broken)
        self.assertIn("approval could not be read", str(cm.exception))

    def test_another_platform_or_a_changed_answer_is_refused(self):
        for counts in (report(os="macos"), report(query(rows=0, allocs=1))):
            with self.assertRaises(freeze.FreezeError):
                plan_for(counts)

    def test_a_missing_baseline_is_a_maintainer_act(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        with self.assertRaises(freeze.FreezeError) as cm:
            freeze.plan(REPO, 5, Path(d.name, "o"), Path(d.name), FakeGh(counts=report()))
        self.assertIn("maintainer", str(cm.exception))


class ForgedArtifact(unittest.TestCase):
    """A pull request author controls the counts artifact their own run
    produces (ADR-1006 decision 4). A forged file can only LOWER the
    baseline, and the gate then fails every honest measurement."""

    def test_forged_higher_counts_are_never_committed_without_approval(self):
        result, _, _ = plan_for(report(query(allocs=1_000_000)))
        self.assertTrue(result["regressed"])  # the workflow refuses a regression without the label and environment

    def test_forged_lower_counts_are_planned_but_the_next_honest_run_fails_the_gate(self):
        forged = report(query(allocs=1))
        result, out, _ = plan_for(forged)
        self.assertFalse(result["regressed"])  # it passes the improvement-only check ...
        code, text = run_script("perf_det_compare.py", ["gate"], [json.loads((out / "baseline.json").read_text()), report()])
        self.assertEqual(code, 1)  # ... and the honest measurement now exceeds the forged baseline
        self.assertIn("ROSE", text)
        self.assertIn("Escalate when:", text)

    def test_a_forged_artifact_for_another_platform_or_queries_is_refused(self):
        for counts in (report(arch="aarch64"), report(query(query_sha256="forged"))):
            with self.assertRaises(freeze.FreezeError):
                plan_for(counts)


class HarnessPath(unittest.TestCase):
    """A pull request that changes the measuring harness never re-freezes on the author's say alone."""

    def plan_with(self, files, approved, counts=None):
        d, root = with_baseline(report())
        gh = FakeGh(counts=counts or report(query(allocs=99)))
        gh.files = files
        return freeze.plan(REPO, 5, Path(d.name) / "out", root, gh, lambda *_: approved)

    def test_an_engine_only_improvement_stays_on_the_author_path(self):
        result = self.plan_with([{"filename": "relate/relate-executor/src/x.rs"}], approved=False)
        self.assertEqual((result["maintainer_path"], result["harness_touched"]), (False, []))

    def test_a_harness_touching_improvement_needs_the_maintainer_path(self):
        for name in ("testing/relate-query-latency/src/counts.rs", "testing/relate-test-support/src/lib.rs",
                     "scripts/perf_det_measure.sh", "testing/relate-query-latency/workloads/q1.cypher",
                     "testing/relate-datasets/src/lib.rs", "rust-toolchain.toml", ".github/actions/setup-rust-ci/action.yml",
                     ".github/workflows/perf-det.yml", ".github/perf-det-paths.txt", ".github/workflows/ci.yml"):
            result = self.plan_with([{"filename": name}], approved=False)
            self.assertTrue(result["maintainer_path"], name)
            self.assertFalse(result["approved"], name)
            self.assertEqual(result["harness_touched"], [name])

    def test_narrowing_the_path_list_needs_the_maintainer_approval(self):
        # ADR-1053: the list arms the check, so editing it is how a pull request
        # would switch the gate off for its own change.
        self.assertIn(".github/perf-det-paths.txt", freeze.HARNESS_PREFIXES)
        unapproved = self.plan_with([{"filename": ".github/perf-det-paths.txt"}], approved=False)
        self.assertTrue(unapproved["maintainer_path"])
        self.assertFalse(unapproved["approved"])
        approved = self.plan_with([{"filename": ".github/perf-det-paths.txt"}], approved=True)
        self.assertTrue(approved["approved"])

    def test_a_rename_out_of_the_harness_counts(self):
        result = self.plan_with([{"filename": "docs/x.md", "previous_filename": "scripts/perf_det_compare.py"}], approved=False)
        self.assertTrue(result["maintainer_path"])

    def test_a_harness_touching_pull_request_is_allowed_with_the_approval_verdict(self):
        result = self.plan_with([{"filename": "scripts/perf_det_measure.sh"}], approved=True)
        self.assertEqual((result["maintainer_path"], result["approved"], result["regressed"]), (True, True, False))


class Commit(unittest.TestCase):
    def planned(self, counts=None):
        return plan_for(counts or report(query(allocs=99)))

    def test_the_commit_has_the_planned_head_as_parent_and_the_ref_moves_without_force(self):
        result, out, gh = self.planned()
        path = freeze.commit(REPO, 5, out, result["plan_sha256"], gh)
        self.assertEqual(path, "baselines/perf-det-linux-x86_64.json")
        by_name = {url.rsplit("/", 1)[-1]: (method, body) for method, url, body in gh.writes}
        self.assertEqual(base64.b64decode(by_name["blobs"][1]["content"]).decode(), (out / "baseline.json").read_text())
        tree = by_name["trees"][1]
        self.assertEqual(tree["base_tree"], "tree0")
        self.assertEqual([e["path"] for e in tree["tree"]], [path])
        self.assertEqual(by_name["commits"][1]["parents"], [SHA])
        (ref,) = [w for w in gh.writes if w[1].endswith("/git/refs/heads/feat/x")]
        self.assertEqual((ref[0], ref[2]), ("PATCH", {"sha": "commit3", "force": False}))

    def test_a_branch_name_with_url_metacharacters_is_quoted_in_the_ref_url(self):
        result, out, gh = self.planned()
        gh.pull = pr(head={"sha": SHA, "ref": "feat/a#b", "repo": {"full_name": REPO, "fork": False}})
        plan = json.loads((out / "plan.json").read_text())
        plan["head_ref"] = "feat/a#b"
        text = json.dumps(plan)
        (out / "plan.json").write_text(text)
        freeze.commit(REPO, 5, out, hashlib.sha256(text.encode()).hexdigest(), gh)
        urls = [w[1] for w in gh.writes]
        self.assertIn(f"repos/{REPO}/git/refs/heads/feat/a%23b", urls)

    def test_a_changed_plan_or_baseline_is_refused_before_any_write(self):
        result, out, gh = self.planned()
        with self.assertRaises(freeze.FreezeError):
            freeze.commit(REPO, 5, out, "0" * 64, gh)
        (out / "baseline.json").write_text("{}")
        with self.assertRaises(freeze.FreezeError) as cm:
            freeze.commit(REPO, 5, out, result["plan_sha256"], gh)
        self.assertIn("digest", str(cm.exception))
        self.assertEqual(gh.writes, [])

    def test_a_tampered_plan_path_is_refused(self):
        # plan.json is hashed too: a forged path needs a forged job output, which the artifact cannot reach.
        result, out, gh = self.planned()
        plan = json.loads((out / "plan.json").read_text())
        plan["path"] = ".github/workflows/ci.yml"
        text = json.dumps(plan)
        (out / "plan.json").write_text(text)
        with self.assertRaises(freeze.FreezeError):
            freeze.commit(REPO, 5, out, result["plan_sha256"], gh)
        with self.assertRaises(freeze.FreezeError) as cm:
            freeze.commit(REPO, 5, out, hashlib.sha256(text.encode()).hexdigest(), gh)
        self.assertIn("not a perf-det baseline", str(cm.exception))
        self.assertEqual(gh.writes, [])

    def test_a_head_that_moved_is_refused(self):
        result, out, gh = self.planned()
        gh.pull = pr(head={"sha": "c" * 40, "ref": "feat/x", "repo": {"full_name": REPO, "fork": False}})
        with self.assertRaises(freeze.FreezeError) as cm:
            freeze.commit(REPO, 5, out, result["plan_sha256"], gh)
        self.assertIn("moved", str(cm.exception))
        self.assertEqual(gh.writes, [])


if __name__ == "__main__":
    unittest.main()
