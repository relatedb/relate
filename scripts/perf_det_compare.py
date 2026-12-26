#!/usr/bin/env python3
"""Compare two `perf-det` reports of exact work counts (ADR-0992).

  perf_det_compare.py report BASE HEAD
      Print (and append to $GITHUB_STEP_SUMMARY when set) a table of every
      exact metric that moved. Exit 0 when the reports are comparable,
      whatever moved: the report-only job never fails on a count.
  perf_det_compare.py improvement-only BASE HEAD
      The check behind the author-dispatched re-freeze: exit 0 only when no
      metric of HEAD is worse than BASE (equal or lower everywhere);
      exit 1 naming each regressed metric otherwise; exit 2 when the
      reports are not comparable.

  perf_det_compare.py gate BASELINE HEAD [--base BASE] [--base-baseline FILE]
                       [--approval-repo OWNER/NAME --approval-pr N]
      The per-PR gate (ADR-0992 decision 6): exit 0 only when every exact
      count of HEAD equals the committed BASELINE, in both directions (a rise
      fails, and a drop fails until the baseline is re-frozen). With --base,
      a base measurement that itself differs from the baseline is named as
      drift on the base branch, not as the PR's change. With --base-baseline
      (the baseline file of the PR's base commit), a PR that edits the
      baseline to a worse count needs the `perf-det-regression-approved` label,
      read through scripts/label_approval.py (applied by a maintainer who is
      not the author and not a bot, after the head's push; a bare label name is
      never enough). Exit 1 on a
      failure, 2 when the reports are not comparable. Failures end with the
      remediation block (scripts/remediation.py).

The exact metrics are `allocs`, `alloc_bytes` and `db_hits` per query, each
compared with a threshold of zero: any difference is a difference. Reports
are comparable only for the same schema, workload, scale factor, operating
system, architecture, build kind and the same queries (by id, text hash
and row count: a changed answer is never an improvement).
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Callable, NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parent / "lib"))
from step_summary import append_step_summary  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent))
import label_approval  # noqa: E402
import remediation  # noqa: E402

APPROVAL_LABEL = "perf-det-regression-approved"

# The exact metrics are the fields of `counts::QueryCounts` (Rust).
METRICS = ("allocs", "alloc_bytes", "db_hits")
# Two reports are comparable only when every one of these is present and
# equal: a debug build counts orders of magnitude differently from release.
SAME = ("schema", "workload", "sf", "os", "arch", "build")


class NotComparable(Exception):
    pass


class Move(NamedTuple):
    qid: int
    metric: str
    base: int
    head: int

    @property
    def regressed(self) -> bool:
        return self.head > self.base


def load(path: str) -> dict:
    try:
        return json.loads(Path(path).read_text())
    except OSError as err:
        raise NotComparable(f"{path} cannot be read: {err}") from err
    except json.JSONDecodeError as err:
        raise NotComparable(f"{path} is not valid JSON: {err}") from err


def comparable_key(report: dict, key: str):
    if key not in report:
        raise NotComparable(f"the report has no {key!r}")
    return report[key]


def by_qid(report: dict) -> dict:
    """The report's queries by id; a repeated id is a malformed report."""
    out: dict = {}
    for q in comparable_key(report, "queries"):
        missing = [k for k in ("qid", "query_sha256", "rows", *METRICS) if k not in q]
        if missing:
            raise NotComparable(f"a query entry has no {missing}")
        if q["qid"] in out:
            raise NotComparable(f"q{q['qid']} appears twice in one report")
        out[q["qid"]] = q
    return out


def check_comparable(base: dict, head: dict) -> None:
    """Raise NotComparable unless the two reports measure the same thing."""
    for key in SAME:
        b, h = comparable_key(base, key), comparable_key(head, key)
        if b != h:
            raise NotComparable(f"{key} differs: {b!r} vs {h!r}")


def moves(base: dict, head: dict) -> list[Move]:
    """Every metric that differs. A changed query text or a changed row
    count means the answer changed, which is never an improvement."""
    check_comparable(base, head)
    b, h = by_qid(base), by_qid(head)
    if set(b) != set(h):
        raise NotComparable(f"query ids differ: {sorted(set(b) ^ set(h))}")
    out = []
    for qid in sorted(b):
        if b[qid]["query_sha256"] != h[qid]["query_sha256"]:
            raise NotComparable(f"q{qid} text changed")
        if b[qid]["rows"] != h[qid]["rows"]:
            raise NotComparable(f"q{qid} row count changed: {b[qid]['rows']} vs {h[qid]['rows']}")
        for metric in METRICS:
            if b[qid][metric] != h[qid][metric]:
                out.append(Move(qid, metric, b[qid][metric], h[qid][metric]))
    return out


def render(rows: list[Move]) -> str:
    if not rows:
        return "perf-det: every exact count equals the base's.\n"
    lines = ["| query | metric | base | head | change |", "|---|---|---:|---:|---|"]
    for m in rows:
        kind = "regression" if m.regressed else "improvement"
        lines.append(f"| q{m.qid} | {m.metric} | {m.base} | {m.head} | {kind} ({m.head - m.base:+d}) |")
    return "\n".join(lines) + "\n"


def cmd_report(rows: list[Move]) -> int:
    text = render(rows)
    print(text, end="")
    append_step_summary("## perf-det exact counts (report only)\n\n" + text)
    return 0


def cmd_improvement_only(rows: list[Move]) -> int:
    regressed = [m for m in rows if m.regressed]
    if regressed:
        print("perf-det: refusing the re-freeze, a metric got worse:", file=sys.stderr)
        print(render(regressed), file=sys.stderr, end="")
        return 1
    print(render(rows), end="")
    return 0


GATE = "exact work counts (perf-det)"
GATE_RULE = (
    "ADR-0992: the counts of the 30-query suite are exact (zero variance, proven on Linux "
    "and macOS), so any difference from the committed baseline is real work added or removed, "
    "and the baseline moves in the same pull request."
)


def gate_failure(summary: str, fix: str, escalate: str) -> str:
    return summary + remediation.block(GATE, GATE_RULE, fix, escalate)


def cmd_gate(rows: list[Move], base_rows: list[Move] | None, baseline_change: list[Move] | None,
             approved: Callable[[], bool]) -> int:
    """`approved` is asked only when the baseline was edited to a worse count."""
    if baseline_change:
        worse = [m for m in baseline_change if m.regressed]
        if worse and not approved():
            print(gate_failure(
                "perf-det: this pull request edits the baseline to a WORSE count without approval:\n" + render(worse),
                "a hand-edited regression is refused. Remove the baseline edit and fix the code, or "
                "get a maintainer other than the author to apply the perf-det-regression-approved label AFTER "
                "your last push (a push revokes it; a label you applied yourself does not count), with the metric, "
                "the delta and the reason in the description.",
                "you believe the extra work is deliberate: that is the maintainer's decision, not the author's.",
            ), file=sys.stderr, end="")
            return 1
    if not rows:
        print("perf-det: every exact count equals the committed baseline.")
        return 0
    if base_rows:
        print(gate_failure(
            "perf-det: the BASE of this pull request already differs from the committed baseline "
            "(so this is not caused by the change under review):\n" + render(base_rows),
            "do not edit the baseline in this pull request. A base that moved without a baseline "
            "commit is either a runner-image change or a merge that skipped the re-freeze: ask a "
            "maintainer to re-freeze from the default branch (maintainer path, ADR-1006) and re-run.",
            "the same counts differ on every pull request's base: the runner image changed a count, "
            "which breaks the zero-variance proof; stop and ask the human driver, never loosen the gate.",
        ), file=sys.stderr, end="")
        return 1
    rises = [m for m in rows if m.regressed]
    drops = [m for m in rows if not m.regressed]
    parts = []
    if rises:
        parts.append("a count ROSE (more work than the baseline):\n" + render(rises))
    if drops:
        parts.append("a count DROPPED (less work than the baseline; the baseline must move with it):\n" + render(drops))
    fix = (
        "a rise is a regression: find the added allocation or row touch and remove it; do not edit the baseline. "
        if rises else ""
    ) + (
        "a drop is an improvement: re-freeze the baseline in this pull request (ADR-1006: dispatch the "
        "perf-det-freeze workflow for this pull request once its `perf-det / Exact work counts` job is green on the head, then "
        "re-run the checks)."
        if drops else ""
    )
    print(gate_failure(
        "perf-det: " + " and ".join(parts), fix,
        "the count moved with no change of yours (compare with the base's counts in the report above): "
        "the runner image changed it; stop and ask the human driver, never loosen the gate; "
        "a deliberate increase needs a maintainer (label perf-det-regression-approved).",
    ), file=sys.stderr, end="")
    return 1


def main(argv: list[str]) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    for name, func in (("report", cmd_report), ("improvement-only", cmd_improvement_only)):
        sp = sub.add_parser(name)
        sp.add_argument("base")
        sp.add_argument("head")
        sp.set_defaults(func=func)
    gp = sub.add_parser("gate")
    gp.add_argument("baseline")
    gp.add_argument("head")
    gp.add_argument("--base")
    gp.add_argument("--base-baseline")
    gp.add_argument("--approval-repo")
    gp.add_argument("--approval-pr", type=int)
    args = p.parse_args(argv)
    try:
        if args.cmd == "gate":
            baseline = load(args.baseline)
            rows = moves(baseline, load(args.head))
            base_rows = moves(baseline, load(args.base)) if args.base else None
            change = moves(load(args.base_baseline), baseline) if args.base_baseline else None
            def approved() -> bool:
                if not (args.approval_repo and args.approval_pr):
                    return False
                try:
                    return label_approval.approval_verdict(args.approval_repo, args.approval_pr, APPROVAL_LABEL)
                except label_approval.ApprovalError as err:
                    print(f"perf-det: the approval could not be read, treated as absent: {err}", file=sys.stderr)
                    return False

            return cmd_gate(rows, base_rows, change, approved)
        rows = moves(load(args.base), load(args.head))
    except NotComparable as err:
        print(f"perf-det: not comparable: {err}", file=sys.stderr)
        print(gate_failure(
            "", "the report and the baseline measure different things (platform, build kind, queries or "
            "answers): re-measure on the CI runner class the baseline was frozen on; a changed query set "
            "or answer needs the baseline re-frozen by the maintainer path.",
            "the runner image or build kind changed under an unchanged tree: stop and ask the human driver.",
        ) if len(argv) and argv[0] == "gate" else "", file=sys.stderr, end="")
        return 2
    return args.func(rows)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
