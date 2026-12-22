"""Tests for scripts/label_approval.py: the maintainer-label approval policy
shared by the API-break escape and the shard exemption table.

Run directly: python3 scripts/tests/test_label_approval.py
"""

from __future__ import annotations

import unittest

from script_loader import ROOT, load

label = load("label_approval", ROOT / "scripts" / "label_approval.py")


class Approval(unittest.TestCase):
    L = "api-break-approved"

    HEAD = "2026-01-02T00:00:00Z"

    def ev(self, kind: str, login: str, typ: str = "User", at: str = "2026-01-03T00:00:00Z") -> dict:
        return {"event": kind, "label": {"name": self.L}, "actor": {"login": login, "type": typ}, "created_at": at}

    def perm(self, login: str) -> str:
        return {"boss": "admin", "rando": "read"}.get(login, "none")

    def ok(self, events: list[dict]) -> bool:
        return label.approved(events, pr_author="author", label=self.L, permission_of=self.perm, head_pushed_at=self.HEAD)

    def test_maintainer_label_approves(self):
        self.assertTrue(self.ok([self.ev("labeled", "boss")]))

    def test_no_label_does_not(self):
        self.assertFalse(self.ok([]))

    def test_self_applied_label_never_counts(self):
        def admin(_login: str) -> str:
            return "admin"

        self.assertFalse(label.approved([self.ev("labeled", "author")], pr_author="author", label=self.L, permission_of=admin, head_pushed_at=self.HEAD))

    def test_the_author_window_counts_only_when_a_gate_passes_one(self):
        def admin(_login: str) -> str:
            return "admin"

        until = "2027-01-04T00:00:00Z"

        def ok(at: str, head: str = self.HEAD, window: str | None = until) -> bool:
            return label.approved([self.ev("labeled", "author", at=at)], pr_author="author", label=self.L, permission_of=admin, head_pushed_at=head, author_may_approve_until=window)

        self.assertTrue(ok("2026-01-03T00:00:00Z"))
        self.assertFalse(ok("2026-01-03T00:00:00Z", window=None))
        self.assertFalse(ok(until, head="2026-12-31T00:00:00Z"))
        self.assertFalse(ok("2027-02-01T00:00:00Z", head="2027-01-31T00:00:00Z"))

    def test_the_author_window_still_needs_a_maintainer(self):
        self.assertFalse(label.approved([self.ev("labeled", "author")], pr_author="author", label=self.L, permission_of=self.perm, head_pushed_at=self.HEAD, author_may_approve_until="2027-01-04T00:00:00Z"))

    def test_non_maintainer_and_bot_do_not_count(self):
        self.assertFalse(self.ok([self.ev("labeled", "rando")]))
        self.assertFalse(self.ok([self.ev("labeled", "boss", "Bot")]))

    def test_removal_supersedes(self):
        self.assertFalse(self.ok([self.ev("labeled", "boss"), self.ev("unlabeled", "boss")]))

    def test_approval_older_than_the_head_commit_is_revoked(self):
        self.assertFalse(self.ok([self.ev("labeled", "boss", at="2026-01-01T00:00:00Z")]))

    def test_actor_without_a_login_never_counts(self):
        ev = self.ev("labeled", "boss")
        ev["actor"] = {"type": "User"}
        self.assertFalse(self.ok([ev]))

    def test_other_labels_are_ignored(self):
        other = {"event": "labeled", "label": {"name": "x"}, "actor": {"login": "boss", "type": "User"}}
        self.assertFalse(self.ok([other]))


class HeadReachedPr(unittest.TestCase):
    @staticmethod
    def suite(at, prs):
        return {"created_at": at, "pull_requests": [{"number": n} for n in prs]}

    def test_only_suites_attached_to_this_pr_count(self):
        # A staged copy of the commit has an old suite on another branch (no PR).
        suites = [self.suite("2026-01-01T00:00:00Z", []), self.suite("2026-01-01T00:00:01Z", [99]),
                  self.suite("2026-01-03T00:00:00Z", [7])]
        self.assertEqual(label.head_reached_pr_at(suites, [], 7, "abc"), "2026-01-03T00:00:00Z")

    def test_a_later_force_push_moves_the_bar_forward(self):
        suites = [self.suite("2026-01-03T00:00:00Z", [7])]
        events = [{"event": "head_ref_force_pushed", "created_at": "2026-01-04T00:00:00Z"}]
        self.assertEqual(label.head_reached_pr_at(suites, events, 7, "abc"), "2026-01-04T00:00:00Z")

    def test_no_suite_for_this_pr_is_refused(self):
        with self.assertRaises(label.ApprovalError):
            label.head_reached_pr_at([self.suite("2026-01-01T00:00:00Z", [])], [], 7, "abc")


if __name__ == "__main__":
    unittest.main()
