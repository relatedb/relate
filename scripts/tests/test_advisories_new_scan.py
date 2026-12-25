#!/usr/bin/env python3
"""Seeded proof that the advisories-introduced gate's SCAN PATH runs (ADR-0989).

The unit tests feed captured cargo-deny output to the parser. They cannot see a
runner whose cargo-deny never reaches the parser: the first CI failure of this
gate (a missing pinned toolchain whose rustup notices preceded the JSON) lived
entirely outside them, and every earlier green run had returned before
cargo-deny ran because the lock was unchanged. This builds a scratch git
repository whose head commit changes the lock, then runs the real
scripts/advisories_new.py against it, under the repository's own
rust-toolchain.toml:

- SEEDED: the head adds time =0.1.43 (RUSTSEC-2020-0071); the gate must exit 1
  and name the advisory;
- CONTROL: the head adds fnv =1.0.7 (no advisory); the gate must exit 0 and must
  report that it scanned the package (not the "nothing to scan" early return).

Needs cargo, cargo-deny, git, python3 and the network (crates.io, the RustSec
database). Without them the test skips loudly; RELATE_REQUIRE_TOOLS=1 (set by
the cargo-deny workflow, which installs the pinned cargo-deny and toolchain)
turns a missing tool or an unreachable network into a failure.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "advisories_new.py"
REQUIRE = os.environ.get("RELATE_REQUIRE_TOOLS") == "1"


def sh(cwd, *args, check=True):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, check=check)


def git(cwd, *args):
    return sh(cwd, "git", "-c", "user.email=t@t", "-c", "user.name=t", *args)


MANIFEST = '[package]\nname = "seeded"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{deps}'


class ScanPath(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        missing = [t for t in ("cargo", "cargo-deny", "git") if shutil.which(t) is None]
        if missing:
            cls.skip_or_fail(f"not on PATH: {' '.join(missing)}")
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)

    @classmethod
    def skip_or_fail(cls, reason):
        if REQUIRE:
            raise AssertionError(f"{reason} (RELATE_REQUIRE_TOOLS=1)")
        raise unittest.SkipTest(f"{reason}; the cargo-deny workflow installs them and sets RELATE_REQUIRE_TOOLS=1")

    def scratch(self, name, head_deps):
        repo = Path(self.tmp.name) / name
        (repo / "src").mkdir(parents=True)
        (repo / "src" / "lib.rs").write_text("")
        shutil.copy(ROOT / "rust-toolchain.toml", repo / "rust-toolchain.toml")
        shutil.copy(ROOT / "deny.toml", repo / "deny.toml")
        git(repo, "init", "-q", "-b", "main")
        (repo / "Cargo.toml").write_text(MANIFEST.format(deps=""))
        lock = sh(repo, "cargo", "generate-lockfile", check=False)
        if lock.returncode != 0:
            self.skip_or_fail(f"cargo generate-lockfile failed (network?): {lock.stderr.strip()[:300]}")
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "base")
        git(repo, "checkout", "-qb", "head")
        (repo / "Cargo.toml").write_text(MANIFEST.format(deps=head_deps))
        lock = sh(repo, "cargo", "generate-lockfile", check=False)
        if lock.returncode != 0:
            self.skip_or_fail(f"cargo generate-lockfile failed (network?): {lock.stderr.strip()[:300]}")
        git(repo, "commit", "-qam", "head")
        return repo

    def gate(self, repo):
        return subprocess.run([sys.executable, str(SCRIPT), "--base", "main"], cwd=repo, capture_output=True, text=True)

    def test_a_known_advisory_on_an_added_package_goes_red(self):
        out = self.gate(self.scratch("seeded", 'time = "=0.1.43"\n'))
        self.assertEqual(out.returncode, 1, out.stdout + out.stderr)
        self.assertIn("RUSTSEC-2020-0071", out.stdout)

    def test_a_clean_added_package_is_scanned_and_passes(self):
        out = self.gate(self.scratch("control", 'fnv = "=1.0.7"\n'))
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertIn("scanned 1 added or changed package", out.stdout)
        self.assertNotIn("nothing to scan", out.stdout)


if __name__ == "__main__":
    unittest.main()
