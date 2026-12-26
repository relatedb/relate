#!/usr/bin/env python3
"""ADR-1050: a Dependabot PR is a draft for CI purposes until `full-ci`.

GitHub Actions cannot share an expression between workflow files, so the
predicate is one canonical string, repeated verbatim; this test is what keeps
the copies one: it evaluates the canonical string against the cases the ADR
names and fails any workflow that reads the raw draft field outside it.
"""
import os
import re
import unittest

from ci_draft_fixtures import DRAFT, GATED, NOISE, RAW_OK, RULE
from script_loader import ROOT

WORKFLOWS = os.path.join(ROOT, ".github", "workflows")

class Ctx(dict):
    """Dotted lookups where a missing or null key is an empty, falsy Ctx: a chain through null stays null."""

    def __getattr__(self, name):
        value = self.get(name)
        if value is None:
            return Ctx()  # null: falsy, equal to nothing, so a chain through it stays null
        return Ctx(value) if isinstance(value, dict) else value


def evaluate(expr, event):
    py = expr
    py = py.replace("github.event.pull_request.labels.*.name", "labels")
    py = re.sub(r"contains\(labels, '([^']+)'\)", r"('\1' in labels)", py)
    py = py.replace("&&", " and ").replace("||", " or ")
    py = re.sub(r"!(?!=)", " not ", py)
    py = py.replace("github.event.", "ev.")
    labels = [label["name"] for label in event.get("pull_request", {}).get("labels", [])]
    return bool(eval(py, {"__builtins__": {}}, {"ev": Ctx(event), "labels": labels}))  # noqa: S307


def pr(author="alice", draft=False, labels=()):
    """A pull_request payload: `labels` are objects with a `name`, as GitHub sends them."""
    return {"pull_request": {"draft": draft, "user": {"login": author}, "labels": [{"name": n} for n in labels]}}


def read(name):
    with open(os.path.join(WORKFLOWS, name), encoding="utf-8") as fh:
        return fh.read()


class Predicate(unittest.TestCase):
    def test_a_dependabot_pr_without_the_label_is_fast_gate_only(self):
        self.assertTrue(evaluate(DRAFT, pr("dependabot[bot]")))
        self.assertTrue(evaluate(DRAFT, pr("dependabot[bot]", labels=["dependencies"])))

    def test_a_dependabot_pr_with_the_label_runs_the_full_matrix(self):
        self.assertFalse(evaluate(DRAFT, pr("dependabot[bot]", labels=["dependencies", "full-ci"])))

    def test_other_prs_are_unchanged(self):
        self.assertFalse(evaluate(DRAFT, pr("alice")))
        self.assertTrue(evaluate(DRAFT, pr("alice", draft=True)))
        self.assertTrue(evaluate(DRAFT, pr("alice", draft=True, labels=["full-ci"])))
        self.assertFalse(evaluate(DRAFT, pr("alice", labels=["full-ci"])))

    def test_a_non_pull_request_event_is_not_a_draft(self):
        self.assertFalse(evaluate(DRAFT, {}))

    def test_only_full_ci_on_a_dependabot_pr_starts_a_run_from_a_label_event(self):
        ev = lambda author, label: {**pr(author, labels=[label]), "action": "labeled", "label": {"name": label}}  # noqa: E731
        self.assertFalse(evaluate(NOISE, ev("dependabot[bot]", "full-ci")))
        self.assertTrue(evaluate(NOISE, ev("dependabot[bot]", "changelog:none")))
        self.assertTrue(evaluate(NOISE, ev("alice", "full-ci")))
        self.assertTrue(evaluate(NOISE, ev("alice", "changelog:internal")))
        self.assertFalse(evaluate(NOISE, {**pr("alice"), "action": "opened"}))


class Workflows(unittest.TestCase):
    def test_the_gated_workflows_use_the_canonical_expressions_and_trigger_on_labeled(self):
        for name in GATED:
            text = read(name)
            self.assertIn(DRAFT, text, f"{name} must read the predicate. {RULE}")
            self.assertIn(NOISE, text, f"{name} must skip a label event that is not `full-ci` on a Dependabot PR. {RULE}")
            self.assertRegex(text, r"types: \[[^\]]*\blabeled\b[^\]]*\]", f"{name} needs the `labeled` type. {RULE}")

    def test_no_workflow_reads_the_raw_draft_field_outside_the_predicate(self):
        for name in sorted(os.listdir(WORKFLOWS)):
            if not name.endswith(".yml"):
                continue
            stripped = read(name).replace(DRAFT, "")
            raw = [ln.strip() for ln in stripped.splitlines()
                   if "github.event.pull_request.draft" in ln and not ln.lstrip().startswith("#")]
            if name in RAW_OK:
                self.assertTrue(raw, f"{name} no longer reads the raw field: drop it from RAW_OK")
            else:
                self.assertEqual(raw, [], f"{name} reads the raw draft field. {RULE}")

    def test_the_noise_group_keeps_a_label_event_from_cancelling_a_running_workflow(self):
        for name in GATED:
            text = read(name)
            self.assertRegex(text, r"group:[^\n]*" + re.escape(NOISE) + r"[^\n]*'-label'", f"{name}. {RULE}")


if __name__ == "__main__":
    unittest.main()
