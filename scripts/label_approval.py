#!/usr/bin/env python3
"""The maintainer-label approval policy, shared by the gates that let a human
waive them: the public-API break escape (scripts/api_gate.py approval,
ADR-0960) and the shard exemption table (scripts/check_shard_exemptions.py).

A label counts when its latest event is an application by a maintainer who is
neither the PR author nor a bot, made no earlier than the head's arrival on
the PR; a push after the approval revokes it, a later removal supersedes it.
One policy, one implementation: a gate imports it, never copies it.
"""

from __future__ import annotations

import sys
from pathlib import Path
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent / "lib"))

from gh import field, flatten_pages, gh_json  # noqa: E402 — the one gh policy (scripts/lib/gh.py)

APPROVER_PERMISSIONS = frozenset({"admin", "maintain", "write"})


class ApprovalError(Exception):
    """A refusal the calling gate reports as one line."""


def api(path: str, *extra: str) -> Any:
    return gh_json(["gh", "api", path, *extra], error=ApprovalError)


def approved(
    events: list[dict[str, Any]],
    *,
    pr_author: str,
    label: str,
    permission_of: Callable[[str], str],
    head_pushed_at: str,
    author_may_approve_until: str | None = None,
) -> bool:
    """True when the latest event for `label` is an application by a
    maintainer who is neither the PR author nor a bot, made at or after
    the head's push (a push after the approval revokes it; ISO-8601 UTC
    timestamps compare as strings). A later removal supersedes it.

    `author_may_approve_until` is a gate's own time-boxed exception: a
    label the author applied before that instant counts too. Only the
    API-break escape passes one (ADR-1017); every other gate leaves it unset."""
    decisive = [e for e in events if e.get("event") in ("labeled", "unlabeled") and e.get("label", {}).get("name") == label]
    if not decisive:
        return False
    last = decisive[-1]
    created_at = field(last, "created_at", str, error=ApprovalError)
    actor = last.get("actor") or {}
    login = actor.get("login")
    return (
        last["event"] == "labeled"
        and actor.get("type") == "User"
        and bool(login)
        and (login != pr_author or (author_may_approve_until is not None and created_at < author_may_approve_until))
        and created_at >= head_pushed_at
        and permission_of(login) in APPROVER_PERMISSIONS
    )


def head_reached_pr_at(suites: list[dict[str, Any]], events: list[dict[str, Any]], pr: int, head_sha: str) -> str:
    """Server-side time the head commit reached THIS pull request: the earliest
    check suite attached to this PR for that commit, or a later force-push
    event. Suites a commit gathered elsewhere (another branch, a throwaway PR)
    do not count, so staging the commit first cannot back-date it. A commit's
    own dates are author-controlled and say nothing about when it arrived."""
    ours = [
        field(suite, "created_at", str, error=ApprovalError)
        for suite in suites
        if any(p.get("number") == pr for p in field(suite, "pull_requests", list, error=ApprovalError))
    ]
    if not ours:
        raise ApprovalError(f"no check suite attached to PR #{pr} exists for head {head_sha}")
    pushed_at = min(ours)
    for ev in events:
        if ev.get("event") == "head_ref_force_pushed":
            pushed_at = max(pushed_at, field(ev, "created_at", str, error=ApprovalError))
    return pushed_at


def approval_verdict(repo: str, pr: int, label: str, *, author_may_approve_until: str | None = None) -> bool:
    """Whether `label` is held on PR `pr` by a maintainer other than its author,
    applied no earlier than the head's push. The verdict only: each gate prints
    its own remediation."""
    events = flatten_pages(api(f"repos/{repo}/issues/{pr}/events", "--paginate", "--slurp"), "issue events", error=ApprovalError)
    pull = api(f"repos/{repo}/pulls/{pr}")
    author = field(field(pull, "user", dict, error=ApprovalError), "login", str, error=ApprovalError)
    head_sha = field(field(pull, "head", dict, error=ApprovalError), "sha", str, error=ApprovalError)
    suites = field(api(f"repos/{repo}/commits/{head_sha}/check-suites"), "check_suites", list, error=ApprovalError)
    pushed_at = head_reached_pr_at(suites, events, pr, head_sha)

    def permission(login: str) -> str:
        return field(api(f"repos/{repo}/collaborators/{login}/permission"), "permission", str, error=ApprovalError)

    return approved(
        events,
        pr_author=author,
        label=label,
        permission_of=permission,
        head_pushed_at=pushed_at,
        author_may_approve_until=author_may_approve_until,
    )
