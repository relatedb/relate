#!/usr/bin/env python3
"""The shard-coverage exemption table only shrinks.

  check_shard_exemptions.py --base-file F --head-file F --bats-file F [--repo OWNER/NAME --pr N]

The table is data: `.github/scripts/tests/shard-exemptions.txt`, one
`package -> lane` per line, `#` comments and blank lines allowed. A package the
head's file adds beyond the base's fails unless a maintainer other than the PR
author applied `shard-exemption-approved` after the last push (the
maintainer-label policy shared with the public-API gate,
scripts/label_approval.py).

Fail closed, never by parsing bash: the head's bats file must not mention the
old in-code table at all (`EXEMPTED`), so the table cannot come back as code a
regex would have to understand; a data line that is not `package -> lane` is an
error; a missing data file is an error.

This script runs from the BASE tree, never the PR head, with the head's files
passed in as data: a check that lived beside the table could be deleted by the
same PR. The workflow step takes it from the base (review-scripts-test.yml).
"""
import argparse
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import label_approval  # noqa: E402
import remediation  # noqa: E402

LABEL = "shard-exemption-approved"
ENTRY = re.compile(r"^(\S+) -> \S.*$")
OLD_TABLE = "EXEMPTED"


def exempted(path: Path) -> set[str]:
    """The packages a data file exempts. A missing file or a malformed line is
    an error, not an empty table: neither may read as 'shrunk'."""
    if not path.is_file():
        raise SystemExit(f"check_shard_exemptions: {path} does not exist; the exemption table is that data file")
    names = set()
    for number, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        m = ENTRY.match(line)
        if not m:
            raise SystemExit(f"check_shard_exemptions: {path}:{number}: expected `package -> lane`, found {raw!r}")
        names.add(m.group(1))
    return names


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base-file", required=True, type=Path)
    ap.add_argument("--head-file", required=True, type=Path)
    ap.add_argument("--bats-file", required=True, type=Path)
    ap.add_argument("--repo")
    ap.add_argument("--pr", type=int)
    args = ap.parse_args(argv)
    if OLD_TABLE in args.bats_file.read_text():
        raise SystemExit(
            f"check_shard_exemptions: {args.bats_file} mentions {OLD_TABLE}; the exemption table is data "
            "(shard-exemptions.txt), never code in the test file"
        )
    added = sorted(exempted(args.head_file) - exempted(args.base_file))
    if not added:
        print("check_shard_exemptions: the exemption table gained no entry")
        return 0
    print(f"check_shard_exemptions: new exemption(s) not on the base: {', '.join(added)}", file=sys.stderr)
    if args.repo and args.pr is not None and label_approval.approval_verdict(args.repo, args.pr, LABEL):
        print(f"check_shard_exemptions: approved by a maintainer ({LABEL})")
        return 0
    remediation.emit(
        "shard exemption table",
        "AGENTS.md: allowlists only shrink; a crate whose tests run in no lane is untested.",
        "Put the crate in a shard's crates=( ... ) list in .sonic/ci.yml (state the wall-clock cost in the PR body) and delete its line from shard-exemptions.txt; never add a line to pass.",
        f"an exemption for a crate that truly runs elsewhere needs a maintainer other than the author to apply the `{LABEL}` label after your last push (not yours to apply; a push revokes it); name the lane that runs it in the PR body.",
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
