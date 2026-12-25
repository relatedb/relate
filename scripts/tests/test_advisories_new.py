#!/usr/bin/env python3
"""Tests for scripts/advisories_new.py (ADR-0989): only advisories on added or
version-changed packages count, and an unreadable scan never passes."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from script_loader import ROOT, load

adv = load("advisories_new", ROOT / "scripts" / "advisories_new.py")
# A real `cargo deny --format json check advisories` capture (time 0.1.43, RUSTSEC-2020-0071).
FIXTURE = (Path(__file__).parent / "fixtures" / "cargo-deny-advisory.jsonl").read_text()


def lock(*pkgs):
    return "version = 4\n" + "".join(f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n' for n, v in pkgs)


class Changed(unittest.TestCase):
    def test_added_and_version_changed_count_untouched_do_not(self):
        base = lock(("a", "1.0.0"), ("time", "0.3.0"), ("keep", "2.0.0"))
        head = lock(("a", "1.0.0"), ("time", "0.1.43"), ("keep", "2.0.0"), ("new", "0.1.0"))
        self.assertEqual(adv.changed_packages(base, head), {("time", "0.1.43"), ("new", "0.1.0")})


class Introduced(unittest.TestCase):
    def test_an_advisory_on_a_changed_package_is_reported(self):
        got = adv.introduced(FIXTURE, {("time", "0.1.43")})
        self.assertEqual([(g[0], g[1], g[2]) for g in got], [("RUSTSEC-2020-0071", "time", "0.1.43")])

    def test_the_same_advisory_on_an_unchanged_package_is_left_to_the_scheduled_scan(self):
        self.assertEqual(adv.introduced(FIXTURE, {("other", "1.0.0")}), [])

    def test_a_version_change_to_the_same_advisory_still_counts_only_at_that_version(self):
        self.assertEqual(adv.introduced(FIXTURE, {("time", "0.1.44")}), [])

    def test_output_without_a_summary_is_a_tool_failure(self):
        without_summary = "\n".join(line for line in FIXTURE.splitlines() if '"type": "summary"' not in line and '"type":"summary"' not in line)
        with self.assertRaises(adv.ScanError):
            adv.introduced(without_summary, {("time", "0.1.43")})

    def test_an_error_diagnostic_that_is_not_an_advisory_is_a_tool_failure(self):
        config_error = '{"type": "diagnostic", "fields": {"code": "config", "severity": "error", "message": "bad deny.toml"}}\n'
        with self.assertRaises(adv.ScanError):
            adv.introduced(config_error + FIXTURE, {("other", "1.0.0")})

    def test_garbage_is_a_tool_failure(self):
        with self.assertRaises(adv.ScanError):
            adv.introduced("not json\n", set())


RUSTUP_NOTICES = (Path(__file__).parent / "fixtures" / "cargo-deny-rustup-stderr.txt").read_text()


class ToolchainNoise(unittest.TestCase):
    """The first CI failure of this gate: the runner had no pinned toolchain, rustup
    installed one mid-scan, and its notices (captured in the fixture) came out on the
    stream the diagnostics use. The scan must fail naming the line, never skip it."""

    def test_rustup_notices_before_the_diagnostics_fail_the_scan_and_are_quoted(self):
        with self.assertRaises(adv.ScanError) as ctx:
            adv.introduced(RUSTUP_NOTICES + FIXTURE, {("time", "0.1.43")})
        self.assertIn("info: syncing channel updates", str(ctx.exception))
        self.assertIn("rust-toolchain.toml", str(ctx.exception))

    def test_a_notice_between_diagnostics_fails_too(self):
        first, rest = FIXTURE.splitlines()[0], "\n".join(FIXTURE.splitlines()[1:])
        with self.assertRaises(adv.ScanError):
            adv.introduced(first + "\nwarn: something\n" + rest + "\n", {("time", "0.1.43")})

    def test_the_scan_never_lets_rustup_install_a_toolchain(self):
        with mock.patch.object(adv.subprocess, "run", side_effect=RuntimeError("stop")) as run:
            with tempfile.TemporaryDirectory() as tmp, mock.patch.object(adv, "git_show", return_value=lock(("a", "1"))), \
                    mock.patch.object(adv, "changed_packages", return_value={("a", "1")}), \
                    mock.patch.object(adv, "base_deny_config", return_value=Path(tmp) / "d.toml"):
                run.side_effect = [subprocess.CompletedProcess([], 0, stdout="abc123\n"), RuntimeError("stop")]
                with self.assertRaises(RuntimeError):
                    adv.run("origin/main")
            self.assertEqual(run.call_args.kwargs["env"]["RUSTUP_AUTO_INSTALL"], "0")


class Summary(unittest.TestCase):
    """A run that did not scan says so in the job summary; it never looks like a pass."""

    def test_the_verdict_line_lands_in_the_job_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "summary.md"
            with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(path)}):
                adv.summary("Cargo.lock unchanged: nothing to scan (cargo-deny did not run)")
            self.assertIn("nothing to scan", path.read_text())


class BasePolicy(unittest.TestCase):
    """The scan reads the merge base's deny.toml, never the PR's."""

    def git(self, cwd, *args):
        subprocess.run(["git", "-c", "user.email=t@t", "-c", "user.name=t", *args], cwd=cwd, check=True, capture_output=True)

    def test_a_pr_that_adds_an_ignore_does_not_change_the_policy_the_scan_uses(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self.git(repo, "init", "-q", "-b", "main")
            (repo / "deny.toml").write_text("[advisories]\nignore = []\n")
            self.git(repo, "add", "deny.toml")
            self.git(repo, "commit", "-qm", "base")
            base = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, capture_output=True, text=True, check=True).stdout.strip()
            (repo / "deny.toml").write_text('[advisories]\nignore = ["RUSTSEC-2020-0071"]\n')
            self.git(repo, "commit", "-qam", "pr adds an ignore")
            dest = repo / "scan.toml"
            cwd = Path.cwd()
            try:
                os.chdir(repo)
                got = adv.base_deny_config(base, dest)
            finally:
                os.chdir(cwd)
            self.assertEqual(got.read_text(), "[advisories]\nignore = []\n")

    def test_the_scan_is_pointed_at_that_file(self):
        cmd = adv.deny_command(Path("/t/deny.toml"))
        self.assertEqual(cmd[cmd.index("--config") + 1], "/t/deny.toml")
        self.assertLess(cmd.index("--config"), cmd.index("check"))


if __name__ == "__main__":
    unittest.main()
