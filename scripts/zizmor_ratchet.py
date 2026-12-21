#!/usr/bin/env python3
"""A ratchet over zizmor's offline findings for `.github/`.

Usage:
  scripts/zizmor_ratchet.py check   [--baseline FILE] [--input FILE]
  scripts/zizmor_ratchet.py update  [--baseline FILE] [--input FILE]

`check` runs `zizmor --offline --format json .github` (or reads --input, the
JSON a prior run wrote) and compares the findings with the committed
baseline, `.github/zizmor-baseline.json`. A finding is identified by its audit,
the file it is in, and its route inside that file (job and step position, no
line numbers, so an edit above it does not move it). It exits 1 when any
identity occurs MORE often than the baseline allows, naming each. A finding the
baseline lists but the tree no longer has is reported as resolved and does not
fail: run `update` to shrink the baseline so the ratchet holds the gain.

`update` rewrites the baseline from the current findings.

Offline on purpose: the online audits (impostor-commit, ref-version-mismatch,
known-vulnerable-actions) depend on the network and on upstream branches that
move without any change here, so they would make the result vary. Environment:
ZIZMOR (the zizmor command, default `zizmor`; `uvx zizmor@1.33.1` works).
"""
from __future__ import annotations

import argparse
import collections
import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "lib"))
from atomic_write import atomic_write  # noqa: E402  (the one atomic-write policy)

ROOT = Path(__file__).resolve().parents[1]
BASELINE = ROOT / ".github" / "zizmor-baseline.json"
VERSION = 1


def route_of(symbolic: dict) -> str:
    parts = []
    for step in symbolic["route"]["route"]:
        (kind, value), = step.items()
        if kind == "Key":
            parts.append(str(value))
        elif kind == "Index":
            parts.append(f"[{value}]")
        else:
            raise SystemExit(f"zizmor_ratchet: unknown route step {kind!r}: this zizmor version needs the script updated")
    return "/".join(parts)


def identity(finding: dict) -> str:
    try:
        symbolic = finding["locations"][0]["symbolic"]
        (kind, key), = symbolic["key"].items()
        ident = finding["ident"]
        route = route_of(symbolic)
    except (KeyError, IndexError, ValueError, TypeError) as error:
        raise SystemExit(f"zizmor_ratchet: a finding has an unrecognised shape ({error!r}); this zizmor version needs the script updated")
    if kind != "Local":
        raise SystemExit(f"zizmor_ratchet: a finding outside the repository ({kind}): {finding['ident']}")
    return f"{ident}|{key['verbatim_path']}|{route}"


def counts(findings: list[dict]) -> collections.Counter:
    return collections.Counter(identity(f) for f in findings)


def parse_json(text: str, what: str) -> object:
    """The one place JSON is parsed: a malformed document refuses with a message naming it."""
    try:
        return json.loads(text)
    except json.JSONDecodeError as error:
        raise SystemExit(f"zizmor_ratchet: {what} is not JSON ({error})")


def run_zizmor() -> list[dict]:
    exe = shlex.split(os.environ.get("ZIZMOR", "zizmor"))
    done = subprocess.run(
        [*exe, "--offline", "--format", "json", ".github"],
        cwd=ROOT, capture_output=True, text=True, check=False,
    )
    # zizmor exits non-zero when it has findings; a crash writes no JSON.
    return parse_json(done.stdout, f"zizmor output (exit {done.returncode}): {done.stderr}")


def load_baseline(path: Path) -> collections.Counter:
    document = parse_json(path.read_text(), str(path))
    if document.get("version") != VERSION:
        raise SystemExit(f"zizmor_ratchet: {path}: unknown baseline version {document.get('version')!r}")
    try:
        entries = {entry["id"]: entry["count"] for entry in document["findings"]}
    except (KeyError, TypeError) as error:
        raise SystemExit(f"zizmor_ratchet: {path}: malformed baseline entry ({error!r})")
    if not all(isinstance(key, str) and isinstance(count, int) and count >= 1 for key, count in entries.items()):
        raise SystemExit(f"zizmor_ratchet: {path}: every entry needs a string id and a positive integer count")
    return collections.Counter(entries)


def write_baseline(path: Path, current: collections.Counter) -> None:
    document = {
        "version": VERSION,
        "note": "Accepted zizmor findings (offline audits). Shrink with `scripts/zizmor_ratchet.py update`; never grow it to pass a check without a reason in the PR.",
        "findings": [{"id": key, "count": current[key]} for key in sorted(current)],
    }
    path.touch(exist_ok=True)  # the shared helper rewrites an existing file, keeping its mode
    atomic_write(path, json.dumps(document, indent=1) + "\n")


def compare(*, current: collections.Counter, baseline: collections.Counter) -> tuple[list[str], list[str]]:
    new = [f"{key} (now {current[key]}, allowed {baseline.get(key, 0)})" for key in sorted(current) if current[key] > baseline.get(key, 0)]
    resolved = [f"{key} (baseline {baseline[key]}, now {current.get(key, 0)})" for key in sorted(baseline) if baseline[key] > current.get(key, 0)]
    return new, resolved


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("check", "update"))
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    parser.add_argument("--input", type=Path, help="read zizmor's JSON from this file instead of running it")
    args = parser.parse_args(argv)

    findings = parse_json(args.input.read_text(), str(args.input)) if args.input else run_zizmor()
    current = counts(findings)
    if args.command == "update":
        write_baseline(args.baseline, current)
        print(f"zizmor_ratchet: baseline written, {sum(current.values())} findings in {len(current)} identities")
        return 0

    new, resolved = compare(current=current, baseline=load_baseline(args.baseline))
    for line in resolved:
        print(f"resolved (run `scripts/zizmor_ratchet.py update` to keep the gain): {line}")
    for line in new:
        print(f"NEW zizmor finding: {line}", file=sys.stderr)
    if new:
        print(f"zizmor_ratchet: {len(new)} new finding(s); fix them or, with a reason in the PR, update the baseline", file=sys.stderr)
        return 1
    print(f"zizmor_ratchet: ok, {sum(current.values())} findings, none new")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
