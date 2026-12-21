#!/usr/bin/env python3
"""The open-fuzz lane fuzzes the dependency build we ship (REL8 fuzz lane).

relate/relate/fuzz is its own cargo workspace, so it has its own Cargo.lock.
A lock generated from scratch resolves newest-compatible versions (arrow,
bytes, zstd, ...) the product does not run, and the lane would find, or miss,
defects in a build nobody ships. The fuzz lock must therefore be the
workspace Cargo.lock plus only the crates the fuzz crate itself adds.

  check_fuzz_lock.py            fail when a fuzz-lock (name, version) is not in
                                the workspace lock, apart from ALLOWED_NEW
  check_fuzz_lock.py --reseed   copy the workspace lock over the fuzz lock and
                                let cargo prune and add only what the crate needs
"""
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKSPACE_LOCK = ROOT / "Cargo.lock"
FUZZ_DIR = ROOT / "relate/relate/fuzz"
FUZZ_LOCK = FUZZ_DIR / "Cargo.lock"
# What the fuzz crate adds on top of the product's build: the harness crate,
# the fuzz crate itself and the structured-input crate libfuzzer-sys pulls.
ALLOWED_NEW = {"libfuzzer-sys", "arbitrary", "relate-open-fuzz"}


def packages(lock: Path) -> set[tuple[str, str]]:
    with lock.open("rb") as f:
        return {(p["name"], p["version"]) for p in tomllib.load(f)["package"]}


def drift(workspace: Path = WORKSPACE_LOCK, fuzz: Path = FUZZ_LOCK) -> list[tuple[str, str]]:
    """Fuzz-lock packages the product's lock does not carry, minus the allowed three."""
    ws = packages(workspace)
    return sorted(p for p in packages(fuzz) - ws if p[0] not in ALLOWED_NEW)


def reseed() -> int:
    shutil.copyfile(WORKSPACE_LOCK, FUZZ_LOCK)
    # `cargo metadata` without --locked adds the missing crates and prunes the
    # rest, resolving nothing already locked to a different version.
    done = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(FUZZ_DIR / "Cargo.toml")],
        capture_output=True, text=True,
    )
    if done.returncode:
        sys.stderr.write(done.stderr)
        return 1
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--reseed"]:
        return reseed()
    if argv:
        sys.stderr.write(__doc__)
        return 2
    bad = drift()
    if not bad:
        print(f"check_fuzz_lock: the fuzz lock resolves only the product's versions (plus {', '.join(sorted(ALLOWED_NEW))})")
        return 0
    for name, version in bad:
        print(f"check_fuzz_lock: {name} {version} is in relate/relate/fuzz/Cargo.lock but not in Cargo.lock")
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import remediation

    remediation.emit(
        "Fuzz lock drift",
        "the open-fuzz lane must fuzz the dependency build the product ships; a lock resolved on its own runs newer versions nobody ships",
        "run `python3 scripts/check_fuzz_lock.py --reseed` and commit relate/relate/fuzz/Cargo.lock",
        "if the reseed adds crates beyond the allowed three, the fuzz crate took a dependency the product lacks: escalate to the human driver (an ADR) before accepting it",
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
