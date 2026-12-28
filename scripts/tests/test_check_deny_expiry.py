#!/usr/bin/env python3
"""scripts/check_deny_expiry.py: a deny.toml advisory ignore past its expiry (or with none) fails
the nightly scan, which until now only osv-scanner's ignores could do."""
import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from datetime import date
from pathlib import Path

try:
    import yaml
except ImportError:  # the runner image carries it; a bare machine skips only the workflow-shape class
    yaml = None
from script_loader import ROOT, load

check = load("check_deny_expiry", ROOT / "scripts" / "check_deny_expiry.py")

TOML = """[advisories]
ignore = [
    { id = "RUSTSEC-2024-0001", reason = "a" }, # expiry: 2027-05-14
    { id = "RUSTSEC-2024-0002", reason = "b" }, # expiry: 2027-03-21
]

[bans]
ignore = [
    { id = "not-an-advisory", reason = "other table" },
]
"""


class Expiry(unittest.TestCase):
    def test_every_ignore_in_date_passes(self):
        self.assertEqual(check.problems(TOML, date(2027, 3, 21)), [], "the expiry day itself is still valid")

    def test_an_expired_ignore_fails_and_names_the_advisory_and_the_day(self):
        found = check.problems(TOML, date(2027, 3, 22))
        self.assertEqual(len(found), 1)
        self.assertIn("RUSTSEC-2024-0002 expired on 2027-03-21", found[0])

    def test_an_ignore_with_no_expiry_fails(self):
        found = check.problems(TOML.replace(" # expiry: 2027-05-14", ""), date(2026, 1, 1))
        self.assertEqual(len(found), 1)
        self.assertIn("RUSTSEC-2024-0001 has no", found[0])

    def test_an_impossible_calendar_date_is_a_problem_not_a_crash(self):
        found = check.problems(TOML.replace("2027-05-14", "2027-02-30"), date(2026, 1, 1))
        self.assertEqual(len(found), 1)
        self.assertIn("impossible expiry date 2027-02-30", found[0])

    def test_an_entry_the_line_scan_cannot_see_is_a_problem_not_a_pass(self):
        inline = TOML.replace('ignore = [\n    { id = "RUSTSEC-2024-0001"', 'ignore = [{ id = "RUSTSEC-2024-0001"', 1)
        found = check.problems(inline, date(2026, 1, 1))
        self.assertEqual(len(found), 1)
        self.assertIn("RUSTSEC-2024-0001 is not on a line of its own", found[0])

    def test_a_file_without_an_advisories_table_is_an_error_not_a_pass(self):
        with self.assertRaises(KeyError):
            check.problems("[bans]\nignore = []\n", date(2026, 1, 1))

    def test_an_indented_table_header_is_still_a_header(self):
        self.assertEqual(check.ignores(TOML.replace("[bans]", "  [bans]")), check.ignores(TOML))

    def test_only_the_advisories_table_is_read(self):
        self.assertEqual([i for _, i, _ in check.ignores(TOML)], ["RUSTSEC-2024-0001", "RUSTSEC-2024-0002"])

    def run_main(self, text, today):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "deny.toml"
            path.write_text(text)
            err = io.StringIO()
            with redirect_stderr(err):
                rc = check.main([str(path), "--today", today])
        return rc, err.getvalue()

    def test_the_command_exits_one_with_the_remediation_on_an_expired_ignore(self):
        rc, err = self.run_main(TOML, "2028-01-01")
        self.assertEqual(rc, 1)
        self.assertIn("never extend it to turn the run green", err)

    def test_the_command_exits_zero_when_nothing_expired(self):
        self.assertEqual(self.run_main(TOML, "2026-12-28")[0], 0)


class CommittedFile(unittest.TestCase):
    def test_every_ignore_in_the_committed_deny_toml_carries_an_expiry(self):
        """Deterministic: the date is not read, only that no ignore lacks the comment the nightly judges."""
        text = (ROOT / "deny.toml").read_text()
        self.assertTrue(check.ignores(text), "deny.toml has advisory ignores")
        self.assertEqual(check.problems(text, date(1970, 1, 1)), [])


# Tracked locks that are test fixtures (a seeded semver canary), and the experimental Vortex lab,
# which is outside the gates until it is reworked.
NOT_SCANNED = {"testing/relate-vortex-lab"}


@unittest.skipUnless(yaml, "needs PyYAML: python3 -m pip install --user pyyaml")
class Coverage(unittest.TestCase):
    def tracked_lock_dirs(self):
        out = subprocess.run(["git", "ls-files", "*Cargo.lock"], cwd=ROOT, capture_output=True, text=True, check=True).stdout
        dirs = {str(Path(f).parent) for f in out.split()}
        return {d for d in dirs if "/fixtures/" not in d}

    def test_the_nightly_scans_every_tracked_cargo_lock_but_the_vortex_lab(self):
        doc = yaml.safe_load((ROOT / ".github/workflows/dependency-advisories.yml").read_text())
        scanned = set(doc["jobs"]["rust"]["strategy"]["matrix"]["lock"])
        self.assertEqual(scanned, self.tracked_lock_dirs() - NOT_SCANNED,
                         "a Cargo.lock the nightly advisory scan does not read ships unscanned (REL8-4494)")

    def test_the_expiry_check_runs_in_the_nightly_after_the_scan_whatever_it_did(self):
        doc = yaml.safe_load((ROOT / ".github/workflows/dependency-advisories.yml").read_text())
        names = [s.get("name", "") for s in doc["jobs"]["rust"]["steps"]]
        self.assertLess(names.index("Scan the lock against the RustSec advisory database"), names.index("Fail on an expired deny.toml ignore"),
                        "an expired ignore adds a failure after the scan, never skips it")
        step = next(s for s in doc["jobs"]["rust"]["steps"] if s.get("name") == "Fail on an expired deny.toml ignore")
        self.assertIn("always()", step["if"])


if __name__ == "__main__":
    unittest.main()
