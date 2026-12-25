#!/usr/bin/env python3
"""Advisories a pull request introduces (ADR-0989).

Runs `cargo deny check advisories` and keeps only the findings that hit a
package the PR adds or whose version it changes relative to the merge-base
`Cargo.lock`. An older advisory on an untouched package stays with the weekly
scheduled scan, so a PR never fails for a finding it did not introduce. The policy is the
merge base's deny.toml, not the PR's: an ignore entry the PR adds takes
effect only once it has landed through review.

Usage: scripts/advisories_new.py [--base REF]      (default origin/main)

Exit 0 clean, 1 an introduced advisory, 2 the scan could not run.

cargo-deny writes its JSON diagnostics to stderr, the stream rustup and cargo
also use for their notices. The scan therefore runs with rustup's toolchain
auto-install off: a runner without the pinned toolchain must fail loudly with
rustup's own error, never download one mid-gate and put its progress lines in
front of the diagnostics. A line that is not JSON fails the scan and is quoted.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import remediation  # noqa: E402

Package = tuple[str, str]  # (name, version)


class ScanError(Exception):
    """The scan could not produce a verdict (exit 2, never a pass)."""


def lock_packages(lock_toml: str) -> set[Package]:
    doc = tomllib.loads(lock_toml)
    packages = doc.get("package", [])
    if not isinstance(packages, list):
        raise ScanError("Cargo.lock has no package list")
    try:
        return {(p["name"], p["version"]) for p in packages}
    except (KeyError, TypeError) as e:
        raise ScanError(f"Cargo.lock package entry without a name or version: {e}") from e


def changed_packages(base_lock: str, head_lock: str) -> set[Package]:
    """Packages in the head lock that the base lock does not hold at that version:
    the added and the version-changed ones."""
    return lock_packages(head_lock) - lock_packages(base_lock)


def introduced(diagnostics_jsonl: str, changed: set[Package]) -> list[tuple[str, str, str, str]]:
    """(advisory id, name, version, title) for each advisory diagnostic that
    names a changed package. A line that is not JSON, or an advisory
    diagnostic without the fields below, is a ScanError: a gate never drops
    what it cannot read."""
    found = []
    seen_summary = False
    for line in diagnostics_jsonl.splitlines():
        if not line.strip():
            continue
        try:
            doc = json.loads(line)
        except json.JSONDecodeError as e:
            raise ScanError(
                f"cargo-deny output line is not JSON ({e}): {line[:200]!r}; the diagnostics stream must carry "
                "JSON only, so a toolchain or cargo notice here means the runner lacks the pinned toolchain "
                "(rust-toolchain.toml)"
            ) from e
        if doc.get("type") == "summary":
            seen_summary = True
            continue
        fields = doc.get("fields", {})
        advisory = fields.get("advisory")
        if advisory is None:
            if fields.get("severity") == "error":
                raise ScanError(f"cargo-deny reported an error that is not an advisory: {fields.get('message')}")
            continue
        try:
            for graph in fields["graphs"]:
                krate = graph["Krate"]
                pkg = (krate["name"], krate["version"])
                if pkg in changed:
                    found.append((advisory["id"], pkg[0], pkg[1], advisory["title"]))
        except (KeyError, TypeError) as e:
            raise ScanError(f"advisory diagnostic has an unexpected shape: {e}") from e
    if not seen_summary:
        raise ScanError("cargo-deny printed no summary; the scan did not finish")
    return found


def git_show(ref: str, path: str) -> str:
    proc = subprocess.run(["git", "show", f"{ref}:{path}"], capture_output=True, text=True)
    if proc.returncode != 0:
        raise ScanError(f"git show {ref}:{path} failed: {proc.stderr.strip()}")
    return proc.stdout


def base_deny_config(merge_base: str, dest: Path) -> Path:
    """The merge base's deny.toml, written to `dest`. The scan uses it, never
    the PR's copy, so a PR cannot silence its own new advisory with an ignore
    entry: a change to the policy takes effect only after it lands."""
    dest.write_text(git_show(merge_base, "deny.toml"))
    return dest


def deny_command(config: Path) -> list[str]:
    return ["cargo", "deny", "--config", str(config), "--format", "json", "check", "advisories"]


def summary(line: str) -> None:
    """The verdict line, on stdout and in the job summary when Actions provides one,
    so a run that did not scan says so and never looks like a pass."""
    print(line)
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(f"**advisories introduced by this change:** {line}\n")


def deny_env() -> dict[str, str]:
    """The environment the scan runs under: rustup may not install a toolchain
    (its progress lines would precede the JSON diagnostics on stderr)."""
    return {**os.environ, "RUSTUP_AUTO_INSTALL": "0"}


def run(base: str) -> list[tuple[str, str, str, str]]:
    merge_base = subprocess.run(["git", "merge-base", base, "HEAD"], capture_output=True, text=True)
    if merge_base.returncode != 0:
        raise ScanError(f"no merge base between {base!r} and HEAD: {merge_base.stderr.strip()}")
    changed = changed_packages(git_show(merge_base.stdout.strip(), "Cargo.lock"), git_show("HEAD", "Cargo.lock"))
    if not changed:
        summary("Cargo.lock unchanged: nothing to scan (cargo-deny did not run)")
        return []
    # cargo-deny exits non-zero when it reports an error-level advisory; the
    # verdict comes from the parsed diagnostics, and a run without a summary
    # line is a tool failure.
    with tempfile.TemporaryDirectory() as tmp:
        config = base_deny_config(merge_base.stdout.strip(), Path(tmp) / "deny.toml")
        scan = subprocess.run(deny_command(config), capture_output=True, text=True, env=deny_env())
    found = introduced(scan.stderr, changed)
    summary(f"scanned {len(changed)} added or changed package(s), {len(found)} advisor{'y' if len(found) == 1 else 'ies'}")
    return found


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--base", default="origin/main")
    args = ap.parse_args(argv)
    try:
        found = run(args.base)
    except Exception as e:  # any failure to reach a verdict is exit 2, never a pass
        print(f"advisories_new: {type(e).__name__}: {e}", file=sys.stderr)
        remediation.emit(
            "cargo deny check advisories (scan did not run)",
            "ADR-0989: a gate that cannot reach a verdict never passes; a PR is not judged on advisories it was never scanned for.",
            "read the error above: a non-JSON line means the runner printed a toolchain or cargo notice (install the pinned toolchain before the scan); a missing summary means cargo-deny died; a git or lock error means the checkout lacks history (fetch-depth: 0).",
            "the error names nothing you can act on, or the same scan fails on main: tell the human driver; never skip the scan or edit the gate to pass.",
        )
        return 2
    for adv, name, version, title in found:
        print(f"::error::{adv} {name} {version}: {title} (introduced by this change)")
    if found:
        print(
            "\n---- cargo deny (advisory introduced by this change) failed ----\n"
            "Why it is a rule: ADR-0989: a change may not add or bump a dependency that carries a known advisory.\n"
            "How to fix: pick a patched version or a different crate for the package named above.\n"
            "Escalate when: no fixed version exists: ask the human driver; the triage lives in deny.toml on main, never edit it to pass.\n"
            "All gates: docs/testing/verification-gates.md",
            file=sys.stderr,
        )
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
