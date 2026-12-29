"""Tests for .agents/skills/security-review/SKILL.md, the instruction file the
per-PR security review lane runs (.github/prompts/opencode-review-security.md).

A model's judgement cannot be run in CI, so the deterministic part is pinned:
the skill's detection table is parsed and applied to seeded pull-request
diffs. A seeded FFI diff with an `unsafe` block and no SAFETY comment, and a
seeded workflow that gives an agent a secret and a write token beside
untrusted PR text, must each produce findings the posting path turns into a
failing verdict; the same code written correctly must produce none. The file
must also keep the structure the protocol and ADR-1063's verdict table rely
on: the three refutation verdicts, the severity and class vocabulary, the
variant sweep, and a category for every checklist domain.
"""

import re
import unittest
from pathlib import Path
from typing import NamedTuple

from script_loader import ROOT, load

SKILL = ROOT / ".agents" / "skills" / "security-review" / "SKILL.md"
FIXTURES = ROOT / "scripts" / "tests" / "fixtures" / "security_review"
POST = load("opencode_review_post", ROOT / ".github" / "scripts" / "opencode-review-post.py")
CLASSIFY = load("pr_classify_diff", ROOT / "scripts" / "pr_classify_diff.py")
# facts.py and verdict_policy.py are the stellar tools the poster already put on
# sys.path: the one diff reader and the one severity/class policy.
import facts as FACTS  # noqa: E402
import verdict_policy as POLICY  # noqa: E402

SEVERITIES = POST.SEVERITIES
CLASSES = POLICY.CLASSES
KIND = "Security review"


class Row(NamedTuple):
    category: str
    signal: re.Pattern
    unless: re.Pattern | None
    severity: str
    cls: str


def table_rows(text):
    """The detection table's rows. A literal pipe inside a code span is
    written `\\|` in the markdown; an `Unless` of `none` is None here, the
    one place that spelling is read."""
    start = text.index("| Category |")
    rows = []
    for line in text[start:].splitlines()[2:]:
        if not line.startswith("|"):
            break
        cells = [c.strip().replace("\\|", "|")
                 for c in re.split(r"(?<!\\)\|", line.strip().strip("|"))]
        cells = [c[1:-1] if c.startswith("`") and c.endswith("`") else c for c in cells]
        category, signal, unless, severity, cls = cells
        rows.append(Row(category, re.compile(signal),
                        None if unless == "none" else re.compile(unless), severity, cls))
    return rows


def added_lines(diff):
    """(path, line number, text, up to three lines either side) for every added
    line of every file in the diff. The sections, the added line numbers and
    the changed ranges come from the repository's own readers (`split_sections`,
    `facts.parse_file_diff`); the neighbours are the file's body lines. A
    deleted file contributes nothing."""
    out = []
    for section in CLASSIFY.split_sections(diff):
        if section.deleted:
            continue
        added, ranges = FACTS.parse_file_diff(section.text)
        lines = section.text.splitlines()
        first_hunk = next(i for i, raw in enumerate(lines) if raw.startswith("@@"))
        body = [raw for raw in lines[first_hunk + 1:] if raw[:1] in ("+", " ")]
        numbers = iter(sorted(added))
        for i, raw in enumerate(body):
            if raw[0] == "+":
                near = [t[1:] for t in body[max(0, i - 3):i] + body[i + 1:i + 4]]
                out.append((section.path, next(numbers), raw[1:], near, ranges))
    return out


def hits(rows, diff_name):
    """The detection table run over a seeded diff: (row, path, line, ranges)."""
    diff = (FIXTURES / diff_name).read_text()
    found = []
    for path, line, content, near, ranges in added_lines(diff):
        for row in rows:
            if row.signal.search(content) and not (
                    row.unless and any(row.unless.search(t) for t in near)):
                found.append((row, path, line, ranges))
    return found


def categories(rows, diff_name):
    return {row.category for row, _p, _l, _r in hits(rows, diff_name)}


def verdict_for(rows, diff_name):
    """What the posting path rules for the findings the table produces: the
    table's severity and class on each hit, scope computed from the diff's own
    changed ranges."""
    findings, hunks = [], {}
    for row, path, line, ranges in hits(rows, diff_name):
        hunks[path] = ranges
        findings.append({"path": path, "line": line, "severity": row.severity,
                         "class": row.cls, "category": row.category,
                         "title": row.category, "why": "seeded", "fix": "seeded"})
    return POST.verdict_from(KIND, POST.with_computed_scope(findings, hunks))


ROWS = table_rows(SKILL.read_text())

# (seeded diff, the categories the table must report, the lane verdict). Each
# vulnerable seed has a clean twin written correctly; the twin reports nothing.
SEEDS = (
    ("ffi_unsafe_no_safety.diff",
     {"unsafe-no-safety", "ffi-extern-entry", "raw-pointer-from-caller"}, "fail"),
    ("ffi_unsafe_with_safety.diff", set(), "pass"),
    ("workflow_agent_untrusted.diff",
     {"ci-pull-request-target", "ci-write-token", "ci-expression-injection",
      "ci-agent-with-secret"}, "fail"),
    ("workflow_agent_clean.diff", set(), "pass"),
    ("query_string_built.diff", {"cypher-string-built", "raw-sql-string"}, "fail"),
    ("query_parameterised.diff", set(), "pass"),
)


class DetectionTable(unittest.TestCase):
    def test_every_row_is_well_formed(self):
        self.assertGreaterEqual(len(ROWS), 8)
        names = [r.category for r in ROWS]
        self.assertEqual(len(names), len(set(names)), "a category repeats")
        for row in ROWS:
            self.assertIn(row.severity, SEVERITIES, row.category)
            self.assertIn(row.cls, CLASSES, row.category)
            if row.severity in POLICY.ALWAYS_IMPORTANT:
                self.assertEqual(row.cls, "important", row.category)

    def test_every_checklist_domain_has_a_category(self):
        names = {r.category for r in ROWS}
        for domain in ("unsafe-no-safety", "ffi-extern-entry", "ci-agent-with-secret",
                       "ci-expression-injection", "tool-description-from-data",
                       "hardcoded-secret", "cypher-string-built", "raw-sql-string",
                       "process-spawn"):
            self.assertIn(domain, names)


class SeededDiffsFailClosed(unittest.TestCase):
    def test_each_seed_reports_its_categories_and_the_lane_rules_on_them(self):
        for diff_name, want, verdict in SEEDS:
            with self.subTest(diff_name):
                self.assertEqual(categories(ROWS, diff_name), want)
                self.assertEqual(verdict_for(ROWS, diff_name)[0], verdict)

    def test_the_check_can_fail_a_weakened_table_lets_the_seed_through(self):
        weakened = table_rows("\n".join(
            line for line in SKILL.read_text().splitlines()
            if not line.startswith("| unsafe-no-safety |")))
        self.assertIn("unsafe-no-safety", categories(ROWS, "ffi_unsafe_no_safety.diff"))
        self.assertNotIn("unsafe-no-safety", categories(weakened, "ffi_unsafe_no_safety.diff"))


class DiffReader(unittest.TestCase):
    def test_a_deleted_file_adds_no_lines_and_does_not_shift_the_next_file(self):
        diff = ("diff --git a/old.rs b/old.rs\ndeleted file mode 100644\n--- a/old.rs\n"
                "+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n"
                "diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n"
                "+++ b/new.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n")
        self.assertEqual([(p, n, t) for p, n, t, _, _ in added_lines(diff)],
                         [("new.rs", 1, "one"), ("new.rs", 2, "two")])


class Structure(unittest.TestCase):
    def setUp(self):
        self.text = SKILL.read_text()

    def test_frontmatter_names_the_skill_the_prompt_invokes(self):
        self.assertTrue(self.text.startswith("---\nname: security-review\n"))
        prompt = (ROOT / ".github" / "prompts" / "opencode-review-security.md").read_text()
        self.assertIn("`.agents/skills/security-review/SKILL.md`", prompt)

    def test_the_refutation_pass_names_three_verdicts_and_what_does_not_rule_out(self):
        for word in ("`confirmed`", "`needs_validation`", "`rejected`",
                     "does **not** rule a finding out"):
            self.assertIn(word, self.text)

    def test_recording_stays_inside_the_protocol_vocabulary(self):
        for word in ("`Critical`", "`High`", "`Medium`", "`Low`", "class `important`",
                     "`needs_validation` is recorded only when", "Variant sweep"):
            self.assertIn(word, self.text)

    def test_every_line_of_the_old_checklist_still_has_a_home(self):
        for word in ("STRIDE", "its inputs, its storage and its outputs", "encoded for where",
                     "`$parameters`", "wildcard", "expiry or a rotation path", "rate limits",
                     "lockfiles", "does not leak data", "carries a test for it",
                     "constrained", "server-side request forgery", "least-privilege"):
            self.assertIn(word, self.text)

    def test_it_stays_read_only_and_treats_the_diff_as_data(self):
        self.assertIn("read-only commands only", self.text)
        self.assertIn("untrusted data", self.text)

    def test_no_third_party_notice_text_is_carried(self):
        self.assertNotIn("Copyright (c)", self.text)
        self.assertNotIn("Permission is hereby granted", self.text)


if __name__ == "__main__":
    unittest.main()
