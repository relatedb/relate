#!/usr/bin/env python3
"""Does a diff touch a path that arms the perf-det check? (ADR-1053)

  perf_det_scope.py --range BASE...HEAD [--paths FILE]

Prints `perf_det=true` or `perf_det=false` (the `$GITHUB_OUTPUT` form) and
exits 0. The patterns come from `.github/perf-det-paths.txt`, the one copy of
the list: `*` matches within a path segment, `**` across segments, a pattern
matches the whole path.

Fail closed: a diff that cannot be read exits non-zero with the reason, which
fails the calling step and so the `CI gate`; an empty base (`...HEAD`, a
first push with no parent) prints `true`, since nothing proves the paths are
untouched. Only an explicit `false` skips the check.
"""

import argparse
import re
import subprocess
import sys
from pathlib import Path

DEFAULT_PATHS = Path(__file__).resolve().parent.parent / ".github" / "perf-det-paths.txt"


def load_patterns(path: Path) -> list[str]:
    patterns = [
        line.strip()
        for line in path.read_text().splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    if not patterns:
        raise ValueError(f"{path} lists no pattern: the check would never run")
    return patterns


def to_regex(pattern: str) -> re.Pattern[str]:
    out, i = [], 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out))


def armed(files: list[str], patterns: list[str]) -> bool:
    regexes = [to_regex(p) for p in patterns]
    return any(r.fullmatch(f) for f in files for r in regexes)


def changed_files(diff_range: str) -> list[str]:
    # --no-renames: a rename out of an armed path must list its source too,
    # or moving code out of `relate/` would read as an untouched diff.
    done = subprocess.run(
        ["git", "diff", "--name-only", "--no-renames", "-z", diff_range], capture_output=True, text=True, check=False
    )
    if done.returncode != 0:
        raise ValueError(f"git diff --name-only --no-renames -z {diff_range} failed: {done.stderr.strip()}")
    # -z: NUL-terminated and never quoted. Without it git quotes a path with a
    # non-ASCII byte, a backslash or a quote, and a quoted name matches no pattern.
    return [name for name in done.stdout.split("\0") if name]


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--range", required=True, dest="diff_range", help="git diff range, e.g. origin/main...HEAD")
    ap.add_argument("--paths", type=Path, default=DEFAULT_PATHS, help="pattern file (default: .github/perf-det-paths.txt)")
    args = ap.parse_args(argv)
    try:
        patterns = load_patterns(args.paths)
        if args.diff_range.startswith("..."):
            print("perf_det=true")
            return 0
        files = changed_files(args.diff_range)
    except (OSError, ValueError) as err:
        print(
            f"perf-det scope: {err}\n"
            "Why it is a rule: ADR-1053 skips the perf-det check only when its paths are provably untouched.\n"
            "Fix: make the diff range resolvable (fetch-depth 0) and keep .github/perf-det-paths.txt non-empty.\n"
            "Escalate when: the range is right and git still fails; a skip is never the fallback.",
            file=sys.stderr,
        )
        return 2
    print(f"perf_det={'true' if armed(files, patterns) else 'false'}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
