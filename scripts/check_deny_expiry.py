#!/usr/bin/env python3
"""Fail on a `deny.toml` advisory ignore that is past its expiry, or has none.

cargo-deny 0.20.x accepts only `id` and `reason` on an ignore entry, so each
entry carries its expiry as a trailing `# expiry: YYYY-MM-DD` comment (see the
header of deny.toml's [advisories] table). Nothing read that comment, so the
nightly advisory scan's promise ("an expired ignore lands here as a new
failure") held for osv-scanner (`effectiveUntil`) and not for the Rust ignores.

An expired ignore is a re-triage prompt: delete it and upgrade the dependency,
or write a fresh reason with a new expiry in its own reviewed change. Never
extend one to turn the run green.

Usage: check_deny_expiry.py [DENY_TOML] [--today YYYY-MM-DD]
Exit 0: every ignore has an expiry that has not passed. Exit 1: names each
offender. Run by the nightly dependency-advisories workflow (never per pull
request: a calendar date must not fail an unrelated change).
"""
import argparse
import re
import sys
import tomllib
from datetime import date
from pathlib import Path

ENTRY = re.compile(r'^\s*\{\s*id\s*=\s*"(?P<id>[^"]+)"')
EXPIRY = re.compile(r"#\s*expiry:\s*(?P<day>\d{4}-\d{2}-\d{2})\s*$")


def ignores(text: str) -> list[tuple[int, str, str | None]]:
    """(line, advisory id, expiry text or None) of every ignore entry in the [advisories] table."""
    found = []
    in_advisories = False
    for number, line in enumerate(text.splitlines(), 1):
        if line.strip().startswith("["):
            in_advisories = line.strip() == "[advisories]"
        if not in_advisories:
            continue
        entry = ENTRY.match(line)
        if entry:
            expiry = EXPIRY.search(line)
            found.append((number, entry["id"], expiry["day"] if expiry else None))
    return found


def declared_ids(text: str) -> list[str]:
    """Every advisory id the [advisories] ignore array declares, as the TOML parser reads it."""
    out = []
    # [advisories] is required: a renamed or removed table would otherwise check nothing and pass.
    for entry in tomllib.loads(text)["advisories"].get("ignore", []):
        out.append(entry if isinstance(entry, str) else entry["id"])
    return out


def problems(text: str, today: date) -> list[str]:
    out = []
    # An entry the line scan cannot see (written inline or split across lines) would pass unchecked.
    seen = {advisory for _, advisory, _ in ignores(text)}
    for advisory in declared_ids(text):
        if advisory not in seen:
            out.append(f"deny.toml: {advisory} is not on a line of its own (`{{ id = \"...\", reason = \"...\" }}, # expiry: YYYY-MM-DD`), so its expiry cannot be read")
    for number, advisory, expiry in ignores(text):
        if expiry is None:
            out.append(f"deny.toml:{number}: {advisory} has no `# expiry: YYYY-MM-DD` comment")
            continue
        try:
            day = date.fromisoformat(expiry)
        except ValueError:
            out.append(f"deny.toml:{number}: {advisory} has an impossible expiry date {expiry}")
            continue
        if day < today:
            out.append(f"deny.toml:{number}: {advisory} expired on {expiry}")
    return out


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("deny_toml", nargs="?", default=str(Path(__file__).resolve().parent.parent / "deny.toml"))
    ap.add_argument("--today", type=date.fromisoformat, default=None, help="the date to judge against (default: today)")
    args = ap.parse_args(argv)
    found = problems(Path(args.deny_toml).read_text(), args.today or date.today())
    for line in found:
        print(f"check_deny_expiry: {line}", file=sys.stderr)
    if found:
        print(
            "check_deny_expiry: an expired ignore is a re-triage prompt: upgrade the dependency and delete the entry, "
            "or write a fresh reason with a new expiry in its own reviewed change; never extend it to turn the run green",
            file=sys.stderr,
        )
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
