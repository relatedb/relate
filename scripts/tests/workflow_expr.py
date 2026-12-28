"""Workflow-file helpers shared by the scripts/tests/ suites that pin a
workflow's alarms: `workflow` loads a file from .github/workflows,
`step_matching` finds the one step with a key value, and `holds` evaluates a
step or job `if:` over a planted context.

`holds` accepts one declared grammar, the one the scheduled lanes use, and
raises on anything outside it or on a name the test never planted:

    expr    := or
    or      := and ('||' and)*
    and     := cmp ('&&' cmp)*
    cmp     := unary (('==' | '!=') unary)?
    unary   := '!' unary | atom
    atom    := '(' or ')' | 'string' | name | call
    name    := dotted lookup in the context, e.g. steps.run.outcome, github.event_name
    call    := success() | failure() | cancelled() | always() | hashFiles('path')

An `if:` with no status call is `success() && (...)`, as GitHub runs it.
String comparison ignores case, as GitHub's does; `!` binds tighter than `==`,
as in GitHub; comparing a boolean with a string is refused.
"""

import re

import yaml
from script_loader import ROOT

_TOKEN = re.compile(r"\s*(\|\||&&|==|!=|[()!,]|'[^']*'|[A-Za-z_][A-Za-z0-9_.\-]*)")
_STATUS = {
    "success": {"success"},
    "failure": {"failure"},
    "cancelled": {"cancelled"},
    "always": {"success", "failure", "cancelled"},
}


def workflow(name):
    return yaml.safe_load((ROOT / ".github/workflows" / name).read_text())


def step_matching(steps, key, value):
    found = [s for s in steps if s.get(key) == value]
    assert len(found) == 1, f"expected exactly one step with {key} {value!r}, found {len(found)}"
    return found[0]


def holds(condition, context, job_status="success", hashes=None):
    """Evaluate `condition` over `context` (nested dicts: steps, github, needs),
    `job_status` ('success', 'failure' or 'cancelled') and `hashes` ({file:
    hashFiles result}, '' for a file that does not exist)."""
    if job_status not in ("success", "failure", "cancelled"):
        raise AssertionError(f"unknown job status {job_status!r}")
    expr = re.sub(r"^\$\{\{(.*)\}\}$", r"\1", str(condition).strip(), flags=re.S).strip()
    tokens, pos = [], 0
    while pos < len(expr):
        m = _TOKEN.match(expr, pos)
        if not m:
            raise AssertionError(f"unsupported expression form at {expr[pos:]!r}: {condition!r}")
        tokens.append(m.group(1))
        pos = m.end()
    state = {"i": 0}

    def peek():
        return tokens[state["i"]] if state["i"] < len(tokens) else None

    def take(expected=None):
        tok = peek()
        if tok is None or (expected is not None and tok != expected):
            raise AssertionError(f"expected {expected or 'more input'} in {condition!r}")
        state["i"] += 1
        return tok

    def lookup(path):
        node = context
        for part in path.split("."):
            if not isinstance(node, dict) or part not in node:
                raise AssertionError(f"{path!r} in {condition!r} is not in the planted context")
            node = node[part]
        return node

    def call(name):
        take("(")
        args = []
        while peek() != ")":
            args.append(take())
            if peek() == ",":
                take()
        take(")")
        if name in _STATUS:
            return job_status in _STATUS[name]
        if name == "hashFiles" and len(args) == 1 and args[0].startswith("'"):
            path = args[0][1:-1]
            if path not in (hashes or {}):
                raise AssertionError(f"hashFiles({path!r}) in {condition!r} is not planted")
            return hashes[path]
        raise AssertionError(f"unsupported function {name!r} in {condition!r}")

    def atom():
        tok = take()
        if tok == "(":
            value = or_()
            take(")")
            return value
        if tok.startswith("'"):
            return tok[1:-1]
        if peek() == "(":
            return call(tok)
        return lookup(tok)

    def unary():
        if peek() == "!":
            take()
            return not unary()
        return atom()

    def cmp():
        left = unary()
        if peek() in ("==", "!="):
            op = take()
            right = unary()
            if isinstance(left, bool) != isinstance(right, bool):
                raise AssertionError(f"comparing a boolean with a string in {condition!r}")
            same = left == right if isinstance(left, bool) else str(left).lower() == str(right).lower()
            return same if op == "==" else not same
        return left

    def and_():
        value = cmp()
        while peek() == "&&":
            take()
            right = cmp()
            value = bool(value) and bool(right)
        return value

    def or_():
        value = and_()
        while peek() == "||":
            take()
            right = and_()
            value = bool(value) or bool(right)
        return value

    result = or_()
    if peek() is not None:
        raise AssertionError(f"unsupported trailing {peek()!r} in {condition!r}")
    if not any(tok in _STATUS for tok in tokens):
        result = job_status == "success" and bool(result)
    return bool(result)
