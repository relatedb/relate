#!/usr/bin/env python3
"""Render one overfit-audit run's results as a GitHub issue body.

    python3 -I scripts/overfit/issue.py --results results.json --date YYYY-MM-DD --sha SHA \\
        --run-url URL --title-out FILE --body-out FILE

The renderer is the last gate between model text and a public issue. It
reads only the fields the deterministic check verified, treats every model
string as hostile (the results file travels through artifacts), and
writes plain text: control and bidirectional characters removed, links and
`@` removed, markdown and HTML escaped, every string length-capped, the
whole body under GitHub's size limit.
"""

import argparse
import json
import re
import sys
import unicodedata
from pathlib import Path

sys.dont_write_bytecode = True

TEXT_MAX = 300
BODY_MAX = 60000  # GitHub rejects issue bodies over 65536
ROWS_MAX = 60  # rows per section; the full list is in the artifact
SAFE_ID = re.compile(r"^[A-Za-z0-9_./:<>,+=\- ]{1,200}$")
SHA = re.compile(r"^[0-9a-f]{7,40}$")
DATE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
RUN_URL = re.compile(r"^https://github\.com/[A-Za-z0-9._-]+/[A-Za-z0-9._-]+/actions/runs/\d+$")
MODES = ("changed", "full", "subset", "calibration")
_LINK = re.compile(r"(?i)\[([^\]]*)\]\([^)]*\)|\b[a-z][a-z0-9+.-]{1,15}://\S*|\bwww\.\S*|\b(?:mailto|javascript|data):\S*")
_MD = re.compile(r"([\\`*_{}\[\]()#+!|~>$^])")


def clean(value, cap: int = TEXT_MAX) -> str:
    """Plain, single-line, inert text from untrusted input."""
    s = unicodedata.normalize("NFKC", value if isinstance(value, str) else repr(value))
    # invisible format characters (zero-width, bidi overrides) vanish; other control and separator characters become spaces
    s = "".join("" if unicodedata.category(c) == "Cf" else " " if unicodedata.category(c)[0] in "CZ" else c for c in s)
    s = _LINK.sub(lambda m: m.group(1) or "[link removed]", s)
    s = s.replace("@", "").replace("`", "'")
    s = " ".join(s.split())
    if len(s) > cap:
        s = s[: cap - 1].rstrip() + "…"
    s = s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
    return _MD.sub(r"\\\1", s)


def code(value, cap: int = 200) -> str:
    """A code span for a catalog or candidate identifier, cleaned when it is not plain."""
    if isinstance(value, str) and SAFE_ID.match(value):
        return f"`{value[:cap]}`"
    return f"`{clean(value, cap).replace(chr(92), '')}`"


def _int(v) -> int:
    return v if isinstance(v, int) and not isinstance(v, bool) and v >= 0 else 0


def _rows(title: str, rows: list, render) -> list:
    out = [f"## {title} ({len(rows)})", ""]
    if not rows:
        return out + ["None.", ""]
    out += [render(r) for r in rows[:ROWS_MAX]]
    if len(rows) > ROWS_MAX:
        out.append(f"- … {len(rows) - ROWS_MAX} more in the `overfit-audit-results` artifact")
    return out + [""]


def _spec(r: dict) -> str:
    return (
        f"- {code(r.get('id'))} ({clean(r.get('kind'), 40)}, {code(r.get('detector'), 8)} line {_int(r.get('line'))}): "
        f"applies to {clean(r.get('applies_to'), 200)}; adr {code(r.get('adr'))}, switch {code(r.get('switch'))}, "
        f"differential test {code(r.get('differential_test'))}. {clean(r.get('rationale'))}"
    )


def _unverified(r: dict) -> str:
    return f"- {code(r.get('id'), 120)} ({clean(r.get('shard'), 60)}): {clean(r.get('reason'), 160)}"


def render(res: dict, *, date: str, sha: str, run_url: str, mode: str) -> tuple:
    """(title, body). Raises ValueError on a header field that is not plain."""
    if not DATE.match(date) or not SHA.match(sha) or mode not in MODES or not RUN_URL.match(run_url):
        raise ValueError("date, sha, mode or run url is not in its fixed shape")
    complete = bool(res.get("complete")) and mode in ("changed", "full")
    shards = res.get("shards") if isinstance(res.get("shards"), dict) else {}
    ok = sum(1 for s in shards.values() if isinstance(s, dict) and s.get("state") == "ok")
    sent = sum(_int(s.get("sent")) for s in shards.values() if isinstance(s, dict))
    lists = {k: res.get(k) if isinstance(res.get(k), list) else [] for k in ("verified", "unverified", "unsure", "cleared", "changed", "gone", "new")}
    new_set = {x for x in lists["new"] if isinstance(x, str)}
    rows = [r for r in lists["verified"] if isinstance(r, dict) and r.get("id") in new_set]
    body = [
        f"<!-- overfit-audit: sha={sha} mode={mode} complete={1 if complete else 0} -->",
        f"Research-only report of the scheduled overfit audit (ADR-1010 point 6): {mode} mode at `{sha[:7]}`, run {run_url}. "
        "It is not a merge gate and no check depends on it. Every row below passed the deterministic checks "
        "(the symbol exists; the ADR, switch and test it names are catalog members); the model's judgment is not verified.",
        "",
        "| | |",
        "| --- | --- |",
        f"| shards audited | {ok} of {len(shards)} produced a checked findings document |",
        f"| candidates sent to the model | {sent} |",
        f"| judged / not judged | {sent - _int(res.get('unjudged'))} / {_int(res.get('unjudged'))} |",
        f"| verified specialisations | {len(lists['verified'])} ({len(new_set)} new, {len(lists['changed'])} changed, {_int(res.get('unchanged'))} unchanged) |",
        f"| cleared (judged general) | {len(lists['cleared'])} |",
        f"| unsure | {len(lists['unsure'])} |",
        f"| unverified model rows | {len(lists['unverified'])} |",
        f"| in the inventory but gone from the tree | {len(lists['gone'])} |",
        "",
    ]
    body += _rows("NEW", rows, _spec)
    body += _rows("CHANGED", [r for r in lists["changed"] if isinstance(r, dict)], lambda r: f"- {code(r.get('id'))}: {clean(r.get('change'), 160)}")
    body += _rows("GONE", [r for r in lists["gone"] if isinstance(r, dict)], lambda r: f"- {code(r.get('id'))}: {clean(r.get('reason'), 160)}")
    body += _rows("UNVERIFIED (model claims that failed the checks; never written to the inventory)", [r for r in lists["unverified"] if isinstance(r, dict)], _unverified)
    body += _rows("UNSURE", [r for r in lists["unsure"] if isinstance(r, dict)], _spec)
    bad = [(k, v) for k, v in sorted(shards.items()) if isinstance(v, dict) and v.get("state") != "ok"]
    if bad:
        body += ["## Shards without a checked document", ""] + [f"- {code(k, 80)}: {clean(v.get('state'), 30)}" for k, v in bad[:ROWS_MAX]] + [""]
    body += [
        "Read the verified rows against `docs/verification/overfit-audit.md`: an entry reaches `docs/verification/specialisations.yaml` "
        "only through a reviewed change, and leaves it only by the shrink-only rule. The full merged results are in the "
        "`overfit-audit-results` artifact of the run.",
    ]
    text = "\n".join(body)
    if len(text) > BODY_MAX:
        text = text[:BODY_MAX].rsplit("\n", 1)[0] + "\n\n(truncated: the rest is in the artifact)"
    return f"overfit-audit {date} @ {sha[:7]}", text


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--results", required=True)
    ap.add_argument("--date", required=True)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--run-url", required=True)
    ap.add_argument("--mode", required=True)
    ap.add_argument("--title-out", required=True)
    ap.add_argument("--body-out", required=True)
    a = ap.parse_args(argv)
    try:
        res = json.loads(Path(a.results).read_text(encoding="utf-8"))
        if not isinstance(res, dict) or res.get("schema") != 1:
            raise ValueError("results are not a schema-1 document")
        title, body = render(res, date=a.date, sha=a.sha, run_url=a.run_url, mode=a.mode)
    except (OSError, ValueError) as e:
        print(f"issue: {e}", file=sys.stderr)
        return 2
    Path(a.title_out).write_text(title, encoding="utf-8")
    Path(a.body_out).write_text(body + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
