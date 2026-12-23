#!/usr/bin/env python3
"""loadtest_pair_inputs.py: validate what a loadtest-pair run was asked to compare.

A dispatch names either a pull request (`pr`) or two commits (`base` and
`head`), never both and never neither. A commit is a full 40-hex SHA; the
workflow then checks that each is reachable from main. Values arrive through
the environment (PAIR_PR, PAIR_BASE, PAIR_HEAD), never through the command
line, so a dispatch input is never interpolated into a shell line.

Prints `mode=pr` or `mode=sha` (the workflow appends it to GITHUB_ENV) and exits 0; on a
refusal prints one `::error::` line that names the fix and exits 1.
"""
import os
import re
import sys

SHA = re.compile(r"[0-9a-f]{40}")
FIX = (
    "dispatch with `pr` (a pull request number) or with `base` and `head` "
    "(each a full 40-hex commit SHA on main), not both"
)


def resolve(pr, base, head):
    """Return ("pr", None) or ("sha", None) on success, (None, reason) on refusal."""
    pr, base, head = (v.strip() for v in (pr, base, head))
    if pr and (base or head):
        return None, "`pr` is given together with `base` or `head`"
    if pr:
        if not re.fullmatch(r"[0-9]{1,7}", pr):
            return None, "`pr` is not a pull request number"
        return "pr", None
    if not base and not head:
        return None, "neither `pr` nor `base` and `head` is given"
    if not (base and head):
        return None, "`base` and `head` must be given together"
    for name, value in (("base", base), ("head", head)):
        if not SHA.fullmatch(value):
            return None, f"`{name}` is not a full 40-hex lowercase commit SHA"
    return "sha", None


def main():
    mode, reason = resolve(
        os.environ.get("PAIR_PR", ""),
        os.environ.get("PAIR_BASE", ""),
        os.environ.get("PAIR_HEAD", ""),
    )
    if mode is None:
        print(f"::error::loadtest-pair inputs refused: {reason}; {FIX}")
        return 1
    print(f"mode={mode}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
