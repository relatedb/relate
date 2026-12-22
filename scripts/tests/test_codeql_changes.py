#!/usr/bin/env python3
"""The CodeQL path table and workflow stay one thing (ADR-1022).

`scripts/codeql_changes.py` names which files belong to which language;
`.github/workflows/codeql.yml` has one analysis job per language, gated on
that table's output. A language added to one and not the other, or an
analysis job with no path condition (so it runs on every pull request, the
cost the advanced setup exists to remove), fails here with the fix.

Run: python3 scripts/tests/test_codeql_changes.py   (needs PyYAML)
"""
from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml
from adr_fixtures import GIT_ENV, GIT_SCRUB, run_git
from child_env import child_env
from script_loader import ROOT, load

codeql_changes = load("codeql_changes", ROOT / "scripts/codeql_changes.py")
WORKFLOW = ROOT / ".github/workflows/codeql.yml"
FIX = (
    "Every language in scripts/codeql_changes.py LANGUAGES needs exactly one `analyze-<language>` "
    "job in .github/workflows/codeql.yml with `needs: changes` and "
    "`if: needs.changes.outputs.<language_with_underscores> == 'true'`; never an analysis job "
    "without a path condition (docs/testing/pr-checks.md, 'CodeQL')."
)


def jobs() -> dict:
    doc = yaml.safe_load(WORKFLOW.read_text())
    return doc["jobs"]


def analyze_jobs() -> dict[str, dict]:
    return {k: v for k, v in jobs().items() if k != "changes"}


class TableAndWorkflow(unittest.TestCase):
    def test_every_language_has_a_filter(self):
        for lang, scope in codeql_changes.LANGUAGES.items():
            has = scope.suffixes or scope.names or scope.name_prefixes or scope.dirs
            self.assertTrue(has, f"{lang} has an empty scope, so it could never run on a PR. {FIX}")

    def test_one_job_per_language_and_no_other(self):
        want = {f"analyze-{lang}" for lang in codeql_changes.LANGUAGES}
        self.assertEqual(set(analyze_jobs()), want, FIX)

    def test_each_job_runs_only_when_its_output_is_true(self):
        for lang in codeql_changes.LANGUAGES:
            job = analyze_jobs()[f"analyze-{lang}"]
            out = codeql_changes.output_name(lang)
            self.assertEqual(job.get("needs"), "changes", f"{lang}: {FIX}")
            self.assertEqual(job.get("if"), f"needs.changes.outputs.{out} == 'true'", f"{lang}: {FIX}")

    def test_the_changes_job_exposes_exactly_the_table(self):
        outs = set(jobs()["changes"]["outputs"])
        self.assertEqual(outs, {codeql_changes.output_name(l) for l in codeql_changes.LANGUAGES}, FIX)

    def test_each_job_analyses_its_own_language_with_pinned_actions(self):
        for lang in codeql_changes.LANGUAGES:
            steps = analyze_jobs()[f"analyze-{lang}"]["steps"]
            init = next(s for s in steps if str(s.get("uses", "")).startswith("github/codeql-action/init@"))
            self.assertEqual(init["with"]["languages"], lang)
            for s in steps:
                uses = str(s.get("uses", ""))
                if "@" in uses:
                    self.assertRegex(uses, r"@[0-9a-f]{40}$", f"{lang}: `{uses}` is not pinned to a commit")

    def test_security_events_write_only_where_results_are_uploaded(self):
        self.assertNotIn("security-events", jobs()["changes"].get("permissions", {}))
        for lang in codeql_changes.LANGUAGES:
            job = analyze_jobs()[f"analyze-{lang}"]
            self.assertEqual(job["permissions"].get("security-events"), "write")

    def test_main_and_the_schedule_keep_every_language(self):
        doc = yaml.safe_load(WORKFLOW.read_text())
        on = doc.get(True, doc.get("on"))
        self.assertIn("push", on)
        self.assertIn("schedule", on)
        script = "\n".join(s.get("run", "") for s in jobs()["changes"]["steps"])
        self.assertIn('!= "pull_request"', script)
        self.assertIn("--all", script)


def detect_script() -> str:
    step = next(s for s in jobs()["changes"]["steps"] if s.get("id") == "detect")
    return step["run"]


class BaseCopyDecides(unittest.TestCase):
    """A pull request must not be able to hide its own language: the `changes`
    job runs the base branch's table, so a head copy that reports rust=false
    cannot win (run the real step in a throwaway repository)."""

    BROKEN = "print('rust=false')\n"

    def git(self, cwd: Path, *args: str) -> str:
        return run_git(cwd, *args, env=GIT_ENV).stdout.strip()

    def run_step(self, base_has_script: bool) -> tuple[dict[str, str], str]:
        with tempfile.TemporaryDirectory() as tmp:
            repo, out, rt = Path(tmp) / "r", Path(tmp) / "out", Path(tmp) / "rt"
            (repo / "scripts").mkdir(parents=True)
            rt.mkdir()
            self.git(repo, "init", "-q", "-b", "main")
            (repo / "README.md").write_text("x\n")
            if base_has_script:
                (repo / "scripts/codeql_changes.py").write_text(
                    (ROOT / "scripts/codeql_changes.py").read_text())
            self.git(repo, "add", "-A")
            self.git(repo, "commit", "-q", "-m", "base")
            self.git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
            # the head: a Rust change and a table that says nothing is touched
            (repo / "scripts/codeql_changes.py").write_text(self.BROKEN)
            (repo / "lib.rs").write_text("fn main() {}\n")
            self.git(repo, "add", "-A")
            self.git(repo, "commit", "-q", "-m", "head")
            env = child_env(GIT_SCRUB, {
                "GITHUB_EVENT_NAME": "pull_request", "GITHUB_BASE_REF": "main",
                "GITHUB_SHA": self.git(repo, "rev-parse", "HEAD"),
                "GITHUB_OUTPUT": str(out), "RUNNER_TEMP": str(rt)})
            out.write_text("")
            done = subprocess.run(["bash", "-c", detect_script()], cwd=repo, env=env,
                                  capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            pairs = dict(line.split("=") for line in out.read_text().split())
            return pairs, done.stdout + done.stderr

    def test_a_head_copy_reporting_rust_false_cannot_win(self):
        pairs, _ = self.run_step(base_has_script=True)
        self.assertEqual(pairs["rust"], "true",
                         "the pull request's own table decided; the base copy must. " + FIX)

    def test_the_bootstrap_pull_request_falls_back_with_a_warning(self):
        pairs, log = self.run_step(base_has_script=False)
        self.assertIn("::warning::", log)
        self.assertEqual(pairs, {"rust": "false"})


class Selection(unittest.TestCase):
    sel = staticmethod(codeql_changes.selected)

    def test_a_docs_only_change_selects_nothing(self):
        self.assertFalse(any(self.sel(["docs/a.md", "README.md"], False).values()))

    def test_each_language_is_selected_by_its_own_file_alone(self):
        sample = {
            "rust": "relate/relate/src/lib.rs",
            "python": "surfaces/relate-python/python/relate/x.py",
            "actions": ".github/workflows/ci.yml",
            "c-cpp": "surfaces/relate-ffi/include/relate.h",
            "csharp": "clients/dotnet/src/Relate.Net/A.cs",
            "go": "clients/go/db.go",
            "java-kotlin": "clients/java/src/main/java/ai/relatedb/A.java",
            "javascript-typescript": "clients/javascript/index.js",
        }
        self.assertEqual(set(sample), set(codeql_changes.LANGUAGES), "a language has no sample file")
        for lang, path in sample.items():
            got = {k for k, v in self.sel([path], False).items() if v}
            self.assertEqual(got, {lang}, f"{path} should select only {lang}")

    def test_the_rust_toolchain_and_lock_arm_rust(self):
        for f in ("Cargo.lock", "rust-toolchain.toml", "relate/relate/Cargo.toml", ".cargo/config.toml"):
            self.assertTrue(self.sel([f], False)["rust"], f)

    def test_everything_and_a_filter_edit_select_every_language(self):
        self.assertTrue(all(self.sel([], True).values()))
        for f in codeql_changes.SELF:
            self.assertTrue(all(self.sel([f], False).values()), f)

    def test_an_empty_change_set_selects_nothing(self):
        self.assertFalse(any(self.sel([], False).values()))


if __name__ == "__main__":
    unittest.main()
