#!/usr/bin/env python3
"""Tests for the ci.yml `CI gate` job (ADR-0976): its needs list covers every
job, and its verdict is the workflow's own expression, never repository code."""

import re
import unittest
from typing import Any

import yaml
from script_loader import ROOT, load
from ci_draft_fixtures import DRAFT, GATED, NOISE

# Jobs of ci.yml the aggregate does not wait for: manual A/B dispatch lanes
# (and the gate itself), and the cache warm-up that runs on main pushes and
# dispatch only (`api-semver-warm`, ADR-0960), and the hourly alert that runs
# after the gate on the scheduled trigger (`hourly-red-alert`, ADR-1029), and the two
# reporting lanes the hourly run calls (`sqlite-gate`, `load-perf`, ADR-1058).
NOT_GATED = {"ci-gate", "test-8core-ab", "python-8core-ab", "api-semver-warm", "hourly-red-alert", "sqlite-gate", "load-perf"}

# A timebox is a positive whole number of minutes no larger than this: the
# policy bound of the job-timeout rule (docs/testing/verification-gates.md).
MAX_TIMEOUT_MINUTES = 120

VERDICT_IF = "contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled')"


def ci_jobs() -> dict[str, Any]:
    doc = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
    if not isinstance(doc, dict) or not isinstance(doc.get("jobs"), dict):
        raise AssertionError("ci.yml has no jobs map")
    return doc["jobs"]


def verdict_step() -> dict[str, Any]:
    return next(s for s in ci_gate_job()["steps"] if s.get("id") == "verdict")


def ci_gate_job() -> dict[str, Any]:
    jobs = ci_jobs()
    if "ci-gate" not in jobs:
        raise AssertionError("ci.yml has no ci-gate job")
    return jobs["ci-gate"]


class NeedsList(unittest.TestCase):
    def test_every_ci_job_is_gated_or_explicitly_not(self):
        needs = set(ci_gate_job()["needs"])
        self.assertEqual(set(ci_jobs()), needs | NOT_GATED, "ci-gate needs drifted from ci.yml")
        self.assertFalse(needs & NOT_GATED)


class PerfDet(unittest.TestCase):
    """ADR-1053: the CI gate waits for the perf-det exact work counts. The
    check is the reusable workflow perf-det.yml; it skips only on an explicit
    `perf_det == 'false'`, so a missing output runs it."""

    IF = "needs.changes.outputs.full_ci == 'true' && needs.changes.outputs.perf_det != 'false'"

    def test_the_gate_waits_for_the_called_workflow(self):
        self.assertIn("perf-det", ci_gate_job()["needs"])
        job = ci_jobs()["perf-det"]
        self.assertEqual(job["uses"], "$/.github/workflows/perf-det.yml")
        self.assertEqual(job["needs"], ["changes"])

    def test_the_skip_is_fail_closed_and_a_draft_skips(self):
        job = ci_jobs()["perf-det"]
        self.assertEqual(job["if"], self.IF)
        self.assertNotIn("== 'true'", job["if"].split("&&")[1], "only an explicit 'false' may skip")

    def test_only_a_draft_pull_request_skips_the_counts_on_its_draft_state(self):
        doc = yaml.safe_load((ROOT / ".github/workflows/perf-det.yml").read_text())
        cond = doc["jobs"]["counts"]["if"]
        self.assertIn("github.event_name != 'pull_request' || github.event.pull_request.draft == false", cond)
        self.assertNotIn("event_name == 'push' || github.event.pull_request.draft", cond, "a scheduled or dispatched run must not skip")

    def test_an_edit_of_ci_yml_arms_the_check(self):
        patterns = (ROOT / ".github/perf-det-paths.txt").read_text().splitlines()
        self.assertIn(".github/workflows/ci.yml", patterns, "ci.yml decides whether the gate waits for perf-det")

    def test_the_caller_grants_what_the_called_gate_reads(self):
        self.assertEqual(ci_jobs()["perf-det"]["permissions"], {"contents": "read", "checks": "read", "pull-requests": "read"})

    def test_the_path_list_is_read_by_the_one_script_in_the_changes_job(self):
        steps = ci_jobs()["changes"]["steps"]
        detect = next(s for s in steps if s.get("id") == "detect")
        # only a pull request reaches the diff read (every push takes the full suite), and it never
        # lets its own head decide: script and list come from the base
        self.assertIn('python3 "$scope_dir/perf_det_scope.py" --range "$range" --paths "$scope_dir/paths.txt"', detect["run"])
        self.assertNotIn('python3 scripts/perf_det_scope.py', detect["run"])
        self.assertIn('git show "origin/${GITHUB_BASE_REF}:scripts/perf_det_scope.py"', detect["run"])
        self.assertIn('git show "origin/${GITHUB_BASE_REF}:.github/perf-det-paths.txt"', detect["run"])
        self.assertIn('echo "perf_det=true" >> "$GITHUB_OUTPUT"', detect["run"].split("git show")[-1])
        self.assertEqual(ci_jobs()["changes"]["outputs"]["perf_det"], "${{ steps.detect.outputs.perf_det }}")

    def test_the_called_workflow_has_no_pull_request_trigger_and_no_paths_copy(self):
        doc = yaml.safe_load((ROOT / ".github/workflows/perf-det.yml").read_text())
        triggers = doc.get("on", doc.get(True))
        self.assertIn("workflow_call", triggers)
        self.assertNotIn("pull_request", triggers)
        self.assertNotIn("paths", triggers["push"], "the one path list is .github/perf-det-paths.txt")
        scope = next(s for s in doc["jobs"]["scope"]["steps"] if s.get("id") == "scope")
        self.assertIn("scripts/perf_det_scope.py", scope["run"])


class MainGuards(unittest.TestCase):
    """A docs-only push to main skips the path-filtered Lint, so the guards
    also run on every main push, unfiltered, and the gate waits for them."""

    def test_the_guards_run_on_every_main_push_with_no_path_filter(self):
        job = ci_jobs()["main-guards"]
        self.assertEqual(job["if"], "github.event_name == 'push' && github.ref == 'refs/heads/main'")
        self.assertNotIn("outputs.code", job["if"])
        self.assertEqual(job["needs"], ["changes"])
        script = "\n".join(step.get("run", "") for step in job["steps"])
        self.assertIn('cargo xtask check-guards --base "$BEFORE"', script)

    def test_the_gate_waits_for_them(self):
        self.assertIn("main-guards", ci_gate_job()["needs"])


class VerdictIsTheWorkflows(unittest.TestCase):
    """A pull request must not be able to change the gate's verdict except by
    editing ci.yml itself: no checkout, no repository script in the job."""

    def test_the_gate_runs_always_with_only_inline_steps(self):
        gate = ci_gate_job()
        self.assertEqual(gate["if"], "always()")
        self.assertEqual(
            [(step["name"], sorted(step)) for step in gate["steps"]],
            [
                ("A needed job failed or was cancelled", ["env", "id", "if", "name", "run"]),
                ("Every needed job succeeded or was skipped", ["name", "run"]),
            ],
            "the gate job's steps are exactly the two inline-shell steps",
        )

    def test_the_verdict_is_exactly_the_expression_over_needs(self):
        verdict = verdict_step()
        self.assertEqual(verdict["if"], VERDICT_IF)
        self.assertEqual(verdict["run"].strip().splitlines()[-1], "exit 1")


def verdict_is_red(expression: str, results: list[str]) -> bool:
    """Evaluate the verdict step's `if:` over the `needs.*.result` values the
    way GitHub does for `contains(needs.*.result, 'x') || ...`: an `||` of
    `contains` terms over the array of results. Any other shape of the
    expression is refused, so a rewrite of it cannot slip past this model."""
    terms = [t.strip() for t in expression.split("||")]
    wanted = []
    for term in terms:
        prefix, suffix = "contains(needs.*.result, '", "')"
        if not (term.startswith(prefix) and term.endswith(suffix)):
            raise AssertionError(f"the verdict expression changed shape: {term!r}; update this model with it")
        wanted.append(term[len(prefix) : -len(suffix)])
    return any(result in wanted for result in results)


class VerdictFlips(unittest.TestCase):
    """The seeded proof: a gate whose needed jobs include a failed, a cancelled
    or only clean ones reads red, red and open. The model is the workflow's own
    expression, so the proof breaks when the expression is edited. It is not
    GitHub's evaluator: a throwaway-workflow run is not checked in."""

    def expression(self) -> str:
        return next(s for s in ci_gate_job()["steps"] if s.get("id") == "verdict")["if"]

    def test_one_failed_needed_job_reads_red(self):
        self.assertTrue(verdict_is_red(self.expression(), ["success", "failure", "skipped"]))

    def test_one_cancelled_needed_job_reads_red(self):
        self.assertTrue(verdict_is_red(self.expression(), ["success", "cancelled", "success"]))

    def test_success_and_skipped_read_open(self):
        self.assertFalse(verdict_is_red(self.expression(), ["success", "skipped", "success"]))
        self.assertFalse(verdict_is_red(self.expression(), []))

    def test_a_reworded_expression_is_refused_by_the_model(self):
        with self.assertRaises(AssertionError):
            verdict_is_red("needs.a.result == 'failure'", ["failure"])

    def test_a_needed_job_the_expression_ignores_would_read_open(self):
        # The gate counts only failure and cancelled: another result (an
        # unknown string) is open, which is why the needs list must stay
        # complete (NeedsList above) and skipped lanes are by design green.
        self.assertFalse(verdict_is_red(self.expression(), ["timed_out"]))


def timebox_problems(jobs: dict[str, Any], callee_jobs) -> list[str]:
    """Why a job map has no timebox on some job. A reusable-workflow call
    cannot carry `timeout-minutes` (GitHub refuses the key), so it is accepted
    only when it is a same-repository `$/.github/workflows/` (or `./`) call and every job of the
    callee carries its own bounded timeout. A remote `uses:` or a callee job
    without one is a problem."""
    problems = []
    for name, job in jobs.items():
        if "uses" in job:
            uses = str(job["uses"])
            if not uses.startswith(LOCAL_CALL_PREFIXES):
                problems.append(f"job `{name}` calls `{uses}`: only a same-repository .github/workflows/ call has no timebox of its own")
                continue
            for callee, cjob in callee_jobs(uses).items():
                problems += timebox_problems({f"{name} / {callee}": cjob}, callee_jobs)
            continue
        minutes = job.get("timeout-minutes")
        if type(minutes) is not int:
            problems.append(f"job `{name}` has no integer timeout-minutes (got {minutes!r})")
        elif not 1 <= minutes <= MAX_TIMEOUT_MINUTES:
            problems.append(f"job `{name}`: {minutes} minutes is not a timebox")
    return problems


LOCAL_CALL_PREFIXES = ("$/.github/workflows/", "./.github/workflows/")


def local_callee_jobs(uses: str) -> dict[str, Any]:
    doc = yaml.safe_load((ROOT / uses[2:]).read_text())
    return doc["jobs"]


class EveryJobHasATimebox(unittest.TestCase):
    """AGENTS.md: every long-running command runs in a timebox. A job without
    `timeout-minutes` can hold the merge queue for GitHub's six-hour default."""

    def test_every_job_sets_a_bounded_timeout(self):
        self.assertEqual(timebox_problems(ci_jobs(), local_callee_jobs), [])

    def test_a_remote_call_and_an_unboxed_callee_still_fail(self):
        self.assertTrue(timebox_problems({"x": {"uses": "someone/repo/.github/workflows/w.yml@v1"}}, local_callee_jobs))
        self.assertTrue(timebox_problems({"x": {"uses": "$/.github/workflows/w.yml"}}, lambda _u: {"j": {"runs-on": "x"}}))
        self.assertTrue(timebox_problems({"x": {"uses": "$/.github/workflows/w.yml"}}, lambda _u: {"j": {"timeout-minutes": 999}}))
        self.assertEqual(timebox_problems({"x": {"uses": "$/.github/workflows/w.yml"}}, lambda _u: {"j": {"timeout-minutes": 5}}), [])

    def test_the_gate_failure_says_a_timeout_is_a_hang(self):
        verdict = verdict_step()
        self.assertIn("HUNG", verdict["run"])
        self.assertIn("never a reason to raise the limit", verdict["run"])


class NoFalseGreen(unittest.TestCase):
    """The gate must not turn green for a run that did not do the work."""

    def test_a_draft_run_reports_under_its_own_context(self):
        name = ci_gate_job()["name"]
        # ADR-1029 adds the hourly no-op arm: it can only be true on the scheduled
        # trigger (the output is empty elsewhere), never on a pull request. ADR-1050: a Dependabot
        # PR without `full-ci` reports as a draft, and a label event that starts nothing under its own name.
        self.assertEqual(
            name,
            f"${{{{ ({NOISE} && 'CI gate (label event)') || ({DRAFT} && 'CI gate (draft)') || "
            "(needs.changes.outputs.noop == 'true' && 'CI gate (hourly, nothing new)') || 'CI gate' }}",
        )

    def detect_script(self):
        return next(s for s in ci_jobs()["changes"]["steps"] if s.get("id") == "detect")["run"]

    def test_a_failed_pull_request_diff_fails_change_detection(self):
        script = self.detect_script()
        self.assertIn('files="$(git diff --name-only "$range")"', script)
        self.assertNotIn("|| true", script, "no diff read may be tolerant: a failed read would skip every code lane")
        self.assertIn("set -euo pipefail", script)

    def test_a_push_to_another_branch_takes_the_full_suite_not_a_last_push_diff(self):
        """REL8-4483: a claude/* push has no pull request context; its last-push diff can be empty or
        unreadable, which used to skip every code lane and report a green CI gate."""
        script = self.detect_script()
        events = " || ".join(f'"${{GITHUB_EVENT_NAME}}" == "{e}"' for e in ("workflow_dispatch", "schedule", "push"))
        arm = f'if [[ {events} ]]; then\n  echo "code=true" >> "$GITHUB_OUTPUT"'
        self.assertIn(arm, script, "the full-suite arm must name push beside dispatch and schedule")
        self.assertNotIn("github.event.before", script)
        # The main push exits earlier with the fast lane, before this arm.
        self.assertLess(script.index('"${GITHUB_REF}" == "refs/heads/main"'), script.index(arm))

    def test_the_hourly_noop_step_fails_when_its_script_does(self):
        step = next(s for s in ci_jobs()["changes"]["steps"] if s.get("id") == "hourly")
        self.assertIn("set -euo pipefail", step["run"])
        self.assertIn("ci_hourly_noop.py", step["run"])

    def test_the_engine_filter_selects_what_the_api_gate_selects_everything_for(self):
        """REL8-4483: api_gate.ALL_CRATES_FILES lists the files that put every crate in scope; each must
        also arm the api-semver job's `engine` filter, or its PR skips the gate."""
        script = self.detect_script()
        api_gate = load("api_gate", ROOT / "scripts" / "api_gate.py")
        for name in sorted(api_gate.ALL_CRATES_FILES):
            arms = [l for l in script.splitlines() if "engine=true" in l and re.search(rf"(^|[\s|]){re.escape(name)}(\||\))", l)]
            self.assertTrue(arms, f"{name} selects every crate in api_gate.py but does not arm the engine filter")


def jobs_without_a_label_event_name(doc: dict[str, Any]) -> list[str]:
    """Jobs whose `name` can report under a normal context on a noise label run (ADR-1050)."""
    shape = re.compile(r"^\$\{\{ \(?" + re.escape(NOISE) + r" && '[^']*(?:''[^']*)* \(label event\)'")
    return [job for job, spec in doc["jobs"].items() if not shape.match(str(spec.get("name", "")))]


class NoiseLabelRunsReportUnderTheirOwnName(unittest.TestCase):
    """A label event that starts nothing must not leave a skipped job under a name a real run reports.

    GitHub reads a skipped check as passing, so a skip under `Changelog placement` or `C ABI header diff`
    at the same commit would hide an earlier red one. Every job of every gated workflow therefore names
    itself `... (label event)` first when the run is a noise label event (ADR-1050)."""

    def test_every_job_of_every_gated_workflow_is_renamed_on_a_noise_run(self):
        for workflow in GATED:
            doc = yaml.safe_load((ROOT / ".github/workflows" / workflow).read_text())
            self.assertIn("labeled", doc[True]["pull_request"]["types"], workflow)
            self.assertEqual(jobs_without_a_label_event_name(doc), [], workflow)

    def test_a_job_added_without_the_rename_is_refused(self):
        doc = {"jobs": {"a": {"name": f"${{{{ {NOISE} && 'A (label event)' || 'A' }}}}"}, "b": {"name": "B"}, "c": {}}}
        self.assertEqual(jobs_without_a_label_event_name(doc), ["b", "c"])


if __name__ == "__main__":
    unittest.main()
