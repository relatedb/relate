#!/usr/bin/env python3
"""Guard: an Actions cache entry is saved from the default branch only.

An entry saved from a pull request is scoped to that PR (`refs/pull/N/merge`):
no other run can read it, and it still counts against the repository's 10 GB
pool, where it evicts the entries `main` saved. "PRs read, main writes"
(ADR-0331, docs/testing/build-caches.md). This scans every workflow and
composite action under .github/ for the cache steps and refuses:

  * a `Swatinem/rust-cache` step whose `save-if` is not true only on the
    default branch: the expression is parsed (comments dropped, `||` branches
    each checked, a top-level `&&` conjunct must be `github.ref ==` the
    default branch ref), so an inverted, negated, commented or widened
    condition is refused, not just an absent one;
  * an `actions/cache/save` step whose `if` is not true only on it;
  * a combined `actions/cache` step (it restores and saves) in a workflow a
    pull request triggers: split it into restore + a main-only save.

Usage: check_cache_save_main_only.py [ROOT]   (ROOT defaults to the repo root)
Exit 0 clean, 1 with one line per finding on stderr.
"""
import glob
import os
import re
import sys
import remediation

STEP_USES = re.compile(r"^(\s*)(?:- )?uses:\s*(Swatinem/rust-cache|actions/cache(?:/(?:save|restore))?)@")
DEFAULT_REF = re.compile(
    r"'refs/heads/main'"
    r"|format\(\s*'refs/heads/\{0\}'\s*,\s*github\.event\.repository\.default_branch\s*\)"
)
REF_EQ = re.compile(
    rf"^github\.ref\s*==\s*(?:{DEFAULT_REF.pattern})$|^(?:{DEFAULT_REF.pattern})\s*==\s*github\.ref$"
)
PR_TRIGGER = re.compile(r"^\s{2}pull_request(?:_target)?:|^on:\s*\[?.*pull_request", re.M)


def condition_text(first_line, block_lines):
    """The value of a `save-if:` / `if:` key as one expression string: the
    inline value or an indented block scalar, YAML comments dropped (a ` #`
    outside a quoted string), and one `${{ }}` wrapper removed."""
    parts = [first_line] if first_line.strip() not in ("", "|", ">", "|-", ">-", "|+", ">+") else []
    parts += block_lines
    text = " ".join(_drop_comment(p) for p in parts).strip()
    wrapped = re.fullmatch(r"\$\{\{(.*)\}\}", text, re.S)
    return (wrapped.group(1) if wrapped else text).strip()


def _drop_comment(line):
    quote = False
    for i, ch in enumerate(line):
        if ch == "'":
            quote = not quote
        elif ch == "#" and not quote and (i == 0 or line[i - 1].isspace()):
            return line[:i]
    return line


def _split_top(expr, op):
    """Split `expr` on `op` outside parentheses and single-quoted strings."""
    out, depth, quote, start, i = [], 0, False, 0, 0
    while i < len(expr):
        ch = expr[i]
        if ch == "'":
            quote = not quote
        elif not quote:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif depth == 0 and expr.startswith(op, i):
                out.append(expr[start:i].strip())
                start = i + len(op)
                i += len(op) - 1
        i += 1
    out.append(expr[start:].strip())
    return out


def _unwrap(expr):
    """Strip one pair of parentheses that encloses the whole expression."""
    if expr.startswith("(") and expr.endswith(")"):
        depth, quote = 0, False
        for i, ch in enumerate(expr):
            if ch == "'":
                quote = not quote
            elif not quote:
                depth += (ch == "(") - (ch == ")")
                if depth == 0 and i < len(expr) - 1:
                    return expr
        return expr[1:-1].strip()
    return expr


def names_default_branch(expr):
    """True only when `expr` is true solely on the default branch: every `||`
    branch holds a top-level `&&` conjunct that is `github.ref == <default
    branch ref>` (either operand order) or itself such an expression. A
    negation, `!=`, a comment, or a bare mention never qualifies."""
    expr = _unwrap(expr.strip())
    branches = _split_top(expr, "||")
    if len(branches) > 1:
        return all(names_default_branch(b) for b in branches)
    for conjunct in _split_top(expr, "&&"):
        conjunct = _unwrap(conjunct)
        if REF_EQ.match(conjunct) or (conjunct != expr and names_default_branch(conjunct)):
            return True
    return False


def key_condition(block, key):
    """The condition under `key:` in a step block, or None when absent."""
    lines = block.split("\n")
    for i, line in enumerate(lines):
        m = re.match(rf"^(\s*)(?:- )?{key}:(.*)$", line)
        if not m:
            continue
        indent = len(m.group(1)) + (2 if re.match(r"^\s*- ", line) else 0)
        rest = []
        for nxt in lines[i + 1 :]:
            if nxt.strip() and len(nxt) - len(nxt.lstrip()) <= indent:
                break
            rest.append(nxt)
        return condition_text(m.group(2), rest)
    return None


def steps(text):
    """Yield (line_no, kind, block) for each cache step: the step's own lines."""
    lines = text.split("\n")
    for i, line in enumerate(lines):
        m = STEP_USES.match(line)
        if not m:
            continue
        key_indent = len(m.group(1)) + (2 if re.match(r"^\s*- ", line) else 0)
        start = i
        # the step starts at its `- ` line: walk back to it
        while start > 0 and not re.match(r"^\s*- ", lines[start]):
            start -= 1
        end = i + 1
        while end < len(lines):
            cur = lines[end]
            if cur.strip():
                indent = len(cur) - len(cur.lstrip())
                if indent < key_indent:
                    break
            end += 1
        yield i + 1, m.group(2), "\n".join(lines[start:end])


def findings(root):
    out = []
    paths = sorted(
        glob.glob(os.path.join(root, ".github/workflows/*.y*ml"))
        + glob.glob(os.path.join(root, ".github/actions/**/action.y*ml"), recursive=True)
    )
    for path in paths:
        text = open(path).read()
        rel = os.path.relpath(path, root)
        pr = bool(PR_TRIGGER.search(text.split("\njobs:")[0]))
        for line_no, kind, block in steps(text):
            where = f"{rel}:{line_no}"
            if kind == "Swatinem/rust-cache":
                save = key_condition(block, "save-if")
                if not (save and names_default_branch(save)):
                    out.append(f"{where}: rust-cache has no save-if limited to the default branch")
            elif kind == "actions/cache/save":
                cond = key_condition(block, "if")
                if not (cond and names_default_branch(cond)):
                    out.append(f"{where}: actions/cache/save has no `if` limited to the default branch")
            elif kind == "actions/cache" and pr:
                out.append(
                    f"{where}: combined actions/cache in a pull-request workflow saves from the PR; "
                    "use actions/cache/restore plus a default-branch-only actions/cache/save"
                )
    return out


def main(argv):
    root = argv[1] if len(argv) > 1 else os.path.join(os.path.dirname(__file__), "..")
    found = findings(os.path.abspath(root))
    for line in found:
        print(line, file=sys.stderr)
    if found:
        remediation.emit(
            "cache saves from the default branch only",
            "docs/testing/build-caches.md: a pull-request cache entry is unreadable by main and evicts main's entries.",
            "Make the cache step save only on the default branch (`save-if: ${{ github.ref == 'refs/heads/main' }}` or the action's equivalent), or restore read-only.",
            None,
        )
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
