"""scripts/check_fuzz_lock.py: the fuzz lock may differ from the workspace lock
only by the three crates the fuzz crate adds; the real files pass today."""
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

chk = load("check_fuzz_lock", ROOT / "scripts" / "check_fuzz_lock.py")


def lock(*pkgs):
    d = Path(tempfile.mkdtemp()) / "Cargo.lock"
    d.write_text("version = 4\n" + "".join(f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n' for n, v in pkgs))
    return d


class Drift(unittest.TestCase):
    def test_a_subset_plus_the_allowed_crates_is_clean(self):
        ws = lock(("a", "1.0.0"), ("b", "2.0.0"))
        fz = lock(("a", "1.0.0"), ("libfuzzer-sys", "0.4.13"), ("arbitrary", "1.5.0"), ("relate-open-fuzz", "0.0.0"))
        self.assertEqual(chk.drift(ws, fz), [])

    def test_a_different_version_of_a_shared_crate_is_drift(self):
        ws = lock(("arrow", "60.1.0"))
        fz = lock(("arrow", "60.2.0"))
        self.assertEqual(chk.drift(ws, fz), [("arrow", "60.2.0")])

    def test_a_new_crate_beyond_the_allowed_three_is_drift(self):
        self.assertEqual(chk.drift(lock(("a", "1.0.0")), lock(("a", "1.0.0"), ("extra", "1.0.0"))), [("extra", "1.0.0")])

    def test_the_committed_fuzz_lock_resolves_only_the_products_versions(self):
        self.assertEqual(chk.drift(), [], "run: python3 scripts/check_fuzz_lock.py --reseed")


if __name__ == "__main__":
    unittest.main()
