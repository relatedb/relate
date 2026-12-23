#!/usr/bin/env python3
"""Prove a Trivy JSON report covers what the scan was meant to cover.

A strict scan of an image Trivy cannot see into (a `FROM scratch` image holds
no OS package database) exits 0 having inspected nothing, which reads as a
pass. This check fails unless the report lists every expected target, so a
green scan means "these targets were inspected and clean".

Usage: check_trivy_report.py REPORT.json --expect SUBSTRING [--expect SUBSTRING ...]

Each --expect must be a substring of at least one result target. Prints one
line per target (type, class, fixable-vulnerability count) so the log shows
what was covered. Exit 0 when every expectation is met, 1 otherwise.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path


def targets(report: dict) -> list[dict]:
    results = report.get("Results")
    if not isinstance(results, list):
        return []
    return results


def check(report: dict, expected: list[str]) -> list[str]:
    """Return the problems; empty when the report covers every expectation."""
    seen = [str(r.get("Target", "")) for r in targets(report)]
    problems = []
    if not seen:
        problems.append("the report lists no targets: the scan inspected nothing")
    for want in expected:
        if not any(want in target for target in seen):
            problems.append(f"expected target not in the report: {want}")
    return problems


def summary(report: dict) -> list[str]:
    lines = []
    for result in targets(report):
        count = len(result.get("Vulnerabilities") or [])
        lines.append(
            f"  {result.get('Target')}  type={result.get('Type')} class={result.get('Class')} vulnerabilities={count}"
        )
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("report", type=Path)
    parser.add_argument("--expect", action="append", default=[], required=True)
    args = parser.parse_args()
    report = json.loads(args.report.read_text())
    print(f"{args.report}: {len(targets(report))} target(s)")
    print("\n".join(summary(report)))
    problems = check(report, args.expect)
    for problem in problems:
        print(f"check_trivy_report: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
