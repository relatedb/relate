#!/usr/bin/env python3
"""Tests for the overfit audit lane: scripts/overfit/{shards,plan,lane,issue}.py
and .github/workflows/overfit-audit.yml.

The shard map's invariants hold against this very tree (every in-scope
non-test file in exactly one shard, none over the cap), the selector and the
plan are deterministic, the findings check rejects every row that does not
verify, the issue renderer neutralises hostile model text, and the workflow
keeps its trust boundaries (no write token near the model, the review
lanes' deny rules verbatim, caps, no PR trigger).

Tests that need the pre-pass tools (scripts/overfit/prepass.py and friends)
skip loudly when they are absent.

Run: python3 scripts/tests/test_overfit_lane.py
"""

import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True  # the overfit tools must leave no __pycache__ (test_overfit.py asserts it)
ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "overfit"))

import deps  # noqa: E402
import issue  # noqa: E402
import plan as plan_mod  # noqa: E402
import shards as sh  # noqa: E402

WORKFLOW = ROOT / ".github" / "workflows" / "overfit-audit.yml"
REVIEW = ROOT / ".github" / "workflows" / "opencode-review-reusable.yml"
needs_prepass = unittest.skipUnless(deps.present(), deps.MISSING)


def git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True).stdout.strip()


def synthetic_map():
    return {
        "schema": 1,
        "cap": 100,
        "shards": [
            {"id": "a", "prefixes": ["relate/relate-executor/src/", "relate/relate-executor/src/exec/gpm/"]},
            {"id": "b", "prefixes": ["relate/relate-executor/src/exec/", "relate/relate-storage/src/"]},
        ],
    }


class ShardMap(unittest.TestCase):
    def test_longest_prefix_owns(self):
        ix = sh.owner_index(synthetic_map())
        self.assertEqual(sh.owner(ix, "relate/relate-executor/src/exec/gpm/walk.rs"), "a")
        self.assertEqual(sh.owner(ix, "relate/relate-executor/src/exec/join.rs"), "b")
        self.assertEqual(sh.owner(ix, "relate/relate-executor/src/lib.rs"), "a")
        self.assertIsNone(sh.owner(ix, "relate/relate-planner/src/lib.rs"))

    def test_check_reports_each_drift(self):
        files = {"relate/relate-executor/src/lib.rs": 60, "relate/relate-executor/src/exec/gpm/x.rs": 50, "relate/relate-planner/src/p.rs": 1}
        problems = sh.check(synthetic_map(), files, cap=100)
        self.assertEqual(len(problems), 2, problems)
        self.assertTrue(any("no shard: relate/relate-planner/src/p.rs" in p for p in problems))
        self.assertTrue(any("shard a has 110 non-test lines, over the cap 100" in p for p in problems))

    def test_check_refuses_a_prefix_owned_twice_and_a_duplicate_id(self):
        m = synthetic_map()
        m["shards"][1]["prefixes"].append("relate/relate-executor/src/")
        self.assertTrue(any("is in shards" in p for p in sh.check(m, {})))
        m = synthetic_map()
        m["shards"][1]["id"] = "a"
        self.assertTrue(any("duplicate shard id" in p for p in sh.check(m, {})))

    def test_generate_packs_under_target_and_assigns_every_file(self):
        files = {}
        for d in ("alpha", "beta", "gamma"):
            for i in range(30):
                files[f"relate/relate-executor/src/{d}/f{i}.rs"] = 400
        for i in range(40):
            files[f"relate/relate-executor/src/morsel_{i % 4}_x{i}.rs"] = 300
        files["relate/relate-write-local/src/lib.rs"] = 50
        files["relate/relate-storage/src/lib.rs"] = 50
        generated = sh.generate(files)
        self.assertEqual(sh.check(generated, files, cap=sh.CAP), [])
        by, lost = sh.sizes(sh.owner_index(generated), files)
        self.assertEqual(lost, [])
        self.assertLessEqual(max(by.values()), sh.TARGET)
        # write-local folds into storage's shard
        ix = sh.owner_index(generated)
        self.assertEqual(sh.owner(ix, "relate/relate-write-local/src/lib.rs"), sh.owner(ix, "relate/relate-storage/src/lib.rs"))
        # a file added later in a descended directory still has an owner
        self.assertIsNotNone(sh.owner(ix, "relate/relate-executor/src/alpha/brand_new.rs"))
        self.assertIsNotNone(sh.owner(ix, "relate/relate-executor/src/brand_new.rs"))
        self.assertEqual(sh.generate(files), generated, "generation is deterministic")

    @needs_prepass
    def test_the_committed_map_covers_this_tree_exactly(self):
        shard_map = sh.load_map()
        files = sh.non_test_lines(ROOT)
        self.assertGreater(len(files), 500, "the scan found no files: the guard would pass vacuously")
        self.assertEqual(sh.check(shard_map, files), [], "regenerate: python3 -I scripts/overfit/shards.py generate --out scripts/overfit/shards.json")
        self.assertEqual(shard_map["cap"], sh.CAP)
        ids = [s["id"] for s in shard_map["shards"]]
        self.assertEqual(len(ids), len(set(ids)))
        self.assertTrue(all(re.fullmatch(r"[a-z0-9-]+", i) for i in ids))

    @needs_prepass
    def test_write_local_and_storage_share_a_shard(self):
        ix = sh.owner_index(sh.load_map())
        wl = next(p for p in sh.non_test_lines(ROOT) if p.startswith("relate/relate-write-local/src/"))
        self.assertTrue(sh.owner(ix, wl).startswith("storage"))


class Inputs(unittest.TestCase):
    def test_a_map_that_is_not_an_object_is_a_value_error(self):
        with tempfile.TemporaryDirectory() as td:
            for text in ("[]", "3", "null", "{}", '{"schema": 1, "shards": 2}', "not json"):
                p = Path(td) / "m.json"
                p.write_text(text)
                with self.assertRaises(ValueError, msg=text):
                    sh.load_map(p)
                self.assertEqual(sh.main(["select", "--map", str(p)]), 2)

    def test_full_is_strict(self):
        self.assertEqual([plan_mod._flag(x) for x in ("", "true", "false", " true ")], [False, True, False, True])
        for bad in ("yes", "1", "True", "ture"):
            with self.assertRaises(ValueError):
                plan_mod._flag(bad)

    def test_colliding_generated_ids_are_refused(self):
        files = {"relate/relate-executor/src/a-b/x.rs": 5000, "relate/relate-executor/src/a_b/x.rs": 5000}
        with self.assertRaises(ValueError):
            sh.generate(files)


class Selector(unittest.TestCase):
    def test_changed_files_map_to_their_shards_in_map_order(self):
        m = synthetic_map()
        got = sh.select(m, full=False, changed=["relate/relate-storage/src/x.rs", "relate/relate-executor/src/exec/gpm/y.rs"])
        self.assertEqual(got, ["a", "b"])
        self.assertEqual(sh.select(m, full=False, changed=["relate/relate-storage/src/x.rs"]), ["b"])
        self.assertEqual(sh.select(m, full=False, changed=[]), [])
        self.assertEqual(sh.select(m, full=False, changed=["README.md", "relate/relate-planner/src/p.rs"]), [])

    def test_full_names_and_no_base(self):
        m = synthetic_map()
        self.assertEqual(sh.select(m, full=True, changed=["x"]), ["a", "b"])
        self.assertEqual(sh.select(m, full=False, changed=None), ["a", "b"])
        self.assertEqual(sh.select(m, full=True, names=["b"]), ["b"])
        with self.assertRaises(ValueError):
            sh.select(m, full=False, names=["nope"])

    def test_git_diff_between_commits(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            git(repo, "init", "-q")
            git(repo, "config", "user.email", "t@example.invalid")
            git(repo, "config", "user.name", "t")
            (repo / "a.rs").write_text("fn a() {}\n")
            (repo / "b.md").write_text("x\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "one")
            first = git(repo, "rev-parse", "HEAD")
            (repo / "a.rs").write_text("fn a() { }\n")
            (repo / "b.md").write_text("y\n")
            (repo / "c.rs").write_text("fn c() {}\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "two")
            second = git(repo, "rev-parse", "HEAD")
            self.assertEqual(sh.changed_files(repo, first, second), ["a.rs", "c.rs"])
            self.assertEqual(sh.changed_files(repo, second, second), [])
            with self.assertRaises(RuntimeError):
                sh.changed_files(repo, "0" * 40, second)


class Plan(unittest.TestCase):
    SHA_A, SHA_B = "a" * 40, "b" * 40

    def run_plan(self, **kw):
        base = dict(event="schedule", default_sha=self.SHA_B, day=15, sha_input="", full=False, shards_input=[], issues=[], repo=ROOT, shard_map=synthetic_map())
        base.update(kw)
        with tempfile.TemporaryDirectory():
            return plan_mod.plan(**base)

    def marker(self, sha, mode="changed", complete=1, login="github-actions"):
        return {"author": {"login": login}, "body": f"text\n<!-- overfit-audit: sha={sha} mode={mode} complete={complete} -->\n"}

    def test_weekly_changed_mode_uses_the_last_complete_audit(self):
        calls = []
        orig_resolve, orig_changed = plan_mod.resolve, plan_mod.sh.changed_files
        plan_mod.resolve = lambda repo, rev: rev
        plan_mod.sh.changed_files = lambda repo, b, h: calls.append((b, h)) or ["relate/relate-storage/src/x.rs"]
        try:
            out = self.run_plan(issues=[self.marker(self.SHA_A)], has_commit=lambda s: True)
        finally:
            plan_mod.resolve, plan_mod.sh.changed_files = orig_resolve, orig_changed
        self.assertEqual((out["mode"], out["base"], out["shards"]), ("changed", self.SHA_A, ["b"]))
        self.assertEqual(calls, [(self.SHA_A, self.SHA_B)])

    def test_marker_rules(self):
        has = lambda s: True
        good = self.marker(self.SHA_A)
        self.assertEqual(plan_mod.last_audited([good], has), self.SHA_A)
        for bad in (
            self.marker(self.SHA_A, complete=0),
            self.marker(self.SHA_A, mode="calibration"),
            self.marker(self.SHA_A, mode="subset"),
            self.marker(self.SHA_A, login="someone"),
            {"author": None, "body": good["body"]},
            {"author": {"login": "github-actions"}, "body": "<!-- overfit-audit: sha=abc mode=full complete=1 -->"},
            {"author": {"login": "github-actions"}, "body": None},
        ):
            self.assertEqual(plan_mod.last_audited([bad], has), "", bad)
        self.assertEqual(plan_mod.last_audited([self.marker(self.SHA_A, complete=0), good], has), self.SHA_A, "skips an incomplete newer run")
        self.assertEqual(plan_mod.last_audited([good], lambda s: False), "", "a commit absent from the clone is no base")

    def test_modes(self):
        orig = plan_mod.resolve
        plan_mod.resolve = lambda repo, rev: rev
        try:
            self.assertEqual(self.run_plan(day=3)["mode"], "full", "monthly sweep: first week of the month")
            self.assertEqual(self.run_plan(day=3)["shards"], ["a", "b"])
            self.assertEqual(self.run_plan(day=15)["mode"], "full", "no previous audit: full")
            self.assertEqual(self.run_plan(day=15, event="workflow_dispatch", full=True)["shards"], ["a", "b"])
            sub = self.run_plan(event="workflow_dispatch", shards_input=["b"], day=3)
            self.assertEqual((sub["mode"], sub["shards"]), ("subset", ["b"]))
            cal = self.run_plan(event="workflow_dispatch", sha_input="93ad5fba3", day=3)
            self.assertEqual((cal["mode"], cal["shards"], cal["base"]), ("calibration", ["a", "b"], ""))
            self.assertEqual(self.run_plan(event="workflow_dispatch", sha_input="93ad5fba3", shards_input=["a"])["shards"], ["a"])
            with self.assertRaises(ValueError):
                self.run_plan(sha_input="not a sha; rm -rf")
        finally:
            plan_mod.resolve = orig

    def test_unchanged_since_the_last_audit_selects_nothing(self):
        orig_r, orig_c = plan_mod.resolve, plan_mod.sh.changed_files
        plan_mod.resolve = lambda repo, rev: rev
        plan_mod.sh.changed_files = lambda repo, b, h: []
        try:
            out = self.run_plan(issues=[self.marker(self.SHA_A)], has_commit=lambda s: True)
        finally:
            plan_mod.resolve, plan_mod.sh.changed_files = orig_r, orig_c
        self.assertEqual(out["shards"], [])


class IssueRenderer(unittest.TestCase):
    HOSTILE = "ping @octocat see [x](http://evil.example/a) and https://evil.example/b www.evil.example <img src=x onerror=alert(1)> `code` **bold** # heading\n- item\n> quote | cell | #123 mail@evil.example \x00\x1b\u202e"

    def results(self, **over):
        row = {
            "id": "relate-executor:store/payload.rs::TRIPLE_KEYS",
            "kind": "storage-form",
            "detector": "D5",
            "line": 220,
            "applies_to": self.HOSTILE,
            "adr": "ADR-0033",
            "switch": "none",
            "differential_test": "none",
            "rationale": self.HOSTILE,
            "verdict": "specialisation",
        }
        res = {
            "schema": 1,
            "complete": True,
            "shards": {"s1": {"state": "ok", "sent": 4, "unjudged": 1}},
            "verified": [row],
            "new": [row["id"]],
            "changed": [{"id": "relate-executor:a.rs::X", "change": self.HOSTILE}],
            "gone": [{"id": "relate-executor:a.rs::Y", "reason": "symbol missing"}],
            "unverified": [{"shard": "s1", "id": self.HOSTILE, "reason": self.HOSTILE}],
            "unsure": [],
            "cleared": ["c"],
            "unchanged": 2,
            "unjudged": 1,
        }
        res.update(over)
        return res

    def render(self, res=None, **kw):
        args = dict(date="2026-12-22", sha="0123456789abcdef0123456789abcdef01234567", run_url="https://github.com/o/r/actions/runs/123", mode="full")
        args.update(kw)
        return issue.render(res or self.results(), **args)

    def test_title_and_marker(self):
        title, body = self.render()
        self.assertEqual(title, "overfit-audit 2026-12-22 @ 0123456")
        first = body.splitlines()[0]
        self.assertEqual(first, "<!-- overfit-audit: sha=0123456789abcdef0123456789abcdef01234567 mode=full complete=1 -->")
        self.assertTrue(plan_mod.MARKER.search(body), "the plan job can read the marker back")

    def test_a_calibration_or_subset_run_is_never_marked_complete(self):
        for mode in ("calibration", "subset"):
            self.assertIn("complete=0", self.render(mode=mode)[1])
        self.assertIn("complete=0", self.render(self.results(complete=False))[1])

    def test_hostile_text_is_inert(self):
        _title, body = self.render()
        visible = body.split("-->", 1)[1]
        self.assertNotIn("@octocat", visible)
        self.assertNotIn("@", visible.replace("overfit-audit", ""))
        for needle in ("http://", "https://evil", "www.", "<img", "<script", "\x00", "\x1b", "\u202e"):
            self.assertNotIn(needle, visible)
        for line in visible.splitlines():
            self.assertFalse(re.match(r"^(#{1,6} |>|\|? ?---)", line) and "evil" in line, line)
        outside = re.sub(r"`[^`\n]*`", "``", visible)
        self.assertIn("&lt;img", outside)
        self.assertNotRegex(outside, r"(?<!\\)[*_<>\[\]]", "no live markdown or HTML outside code spans")

    def test_every_model_string_is_one_line_and_capped(self):
        res = self.results()
        res["verified"][0]["rationale"] = "x" * 5000 + "\nnewline # H1"
        _t, body = self.render(res)
        row = next(l for l in body.splitlines() if l.startswith("- `relate-executor:store/payload.rs::TRIPLE_KEYS`"))
        self.assertLess(len(row), 1000)
        self.assertNotIn("\n# H1", body)

    def test_clean_function_cases(self):
        self.assertEqual(issue.clean("a\u200b@b"), "ab")
        self.assertEqual(issue.clean("see [text](javascript:alert(1))"), "see text\\)", "a stray paren is escaped text")
        self.assertEqual(issue.clean("x" * 400, 10), "x" * 9 + "…")
        self.assertEqual(issue.clean(None), "None")
        self.assertEqual(issue.clean(["@a"]), "\\['a'\\]")

    def test_an_unsafe_identifier_never_breaks_out_of_its_code_span(self):
        self.assertEqual(issue.code("relate-executor:a.rs::B"), "`relate-executor:a.rs::B`")
        out = issue.code("x`\n# heading @a [l](u)")
        self.assertEqual(out.count("`"), 2)
        self.assertNotIn("\n", out)
        self.assertNotIn("@", out)

    def test_header_fields_must_be_plain(self):
        for kw in ({"date": "2026-12-22\nx"}, {"sha": "zz"}, {"mode": "weird"}, {"run_url": "https://evil.example/x"}):
            with self.assertRaises(ValueError):
                self.render(**kw)

    def test_body_is_bounded(self):
        res = self.results()
        res["unverified"] = [{"shard": "s", "id": f"id{i}", "reason": "r" * 150} for i in range(5000)]
        _t, body = self.render(res)
        self.assertLessEqual(len(body), issue.BODY_MAX + 100)
        self.assertIn("more in the `overfit-audit-results` artifact", body)

    def test_garbage_results_render_without_raising(self):
        res = {"schema": 1, "shards": 5, "verified": "x", "new": [1, None], "changed": [3], "gone": None, "unverified": [[]], "unsure": {}}
        _t, body = self.render(res)
        self.assertIn("NEW (0)", body)


@needs_prepass
class Judge(unittest.TestCase):
    """The findings check on a synthetic tree and catalogs."""

    SRC = "const BENCH_KEYS: [&str; 2] = [\"a\", \"b\"];\npub fn special() {}\n"

    def setUp(self):
        import lane

        self.lane = lane
        self.td = tempfile.TemporaryDirectory()
        self.root = Path(self.td.name)
        d = self.root / "relate" / "relate-executor" / "src"
        d.mkdir(parents=True)
        (d / "a.rs").write_text(self.SRC)
        self.cat = {
            "schema": 1,
            "switches": ["env:RELATE_X"],
            "tests": [{"id": "relate/relate-executor/src/a.rs::on_off_equiv", "differential": True}],
            "adrs": [{"id": "ADR-0033", "status": "accepted", "title": "t", "file": "x"}],
        }
        self.sent = [{"id": "relate-executor:a.rs::BENCH_KEYS", "detector": "D5", "kind": "k", "excerpt": "e", "evidence": {"file": "relate/relate-executor/src/a.rs", "line": 1}}]

    def tearDown(self):
        self.td.cleanup()

    def row(self, **over):
        row = {"id": "relate-executor:a.rs::BENCH_KEYS", "verdict": "specialisation", "kind": "bench-shape", "applies_to": "two names", "adr": "ADR-0033", "switch": "env:RELATE_X", "differential_test": "relate/relate-executor/src/a.rs::on_off_equiv", "rationale": "because"}
        row.update(over)
        return row

    def judge(self, rows, **doc):
        d = {"schema": 1, "shard": "s", "findings": rows}
        d.update(doc)
        return self.lane.judge_shard("s", d, self.sent, self.cat, self.root)

    def test_a_good_row_verifies(self):
        r = self.judge([self.row()])
        self.assertEqual((len(r["verified"]), len(r["unverified"]), r["unjudged"]), (1, 0, []))
        self.assertEqual(r["verified"][0]["status"], "switchable+tested")

    def test_bare_test_name_and_none_values(self):
        r = self.judge([self.row(differential_test="on_off_equiv", adr="none", switch="none")])
        self.assertEqual(len(r["verified"]), 1, r)
        self.assertEqual(r["verified"][0]["status"], "tested")

    def test_each_failure_lands_in_unverified_and_the_candidate_stays_unjudged(self):
        bad = {
            "unknown id": self.row(id="relate-executor:a.rs::NOPE"),
            "adr not in catalog": self.row(adr="ADR-9999"),
            "switch not in catalog": self.row(switch="env:INVENTED"),
            "test not in catalog": self.row(differential_test="a.rs::nope"),
            "bad verdict": self.row(verdict="maybe"),
            "bad kind": self.row(kind="vibes"),
            "long rationale": self.row(rationale="x" * 301),
            "empty rationale": self.row(rationale=""),
            "long applies_to": self.row(applies_to="x" * 201),
            "empty applies_to": self.row(applies_to=" "),
            "non-string": self.row(switch=["env:RELATE_X"]),
            "extra key": {**self.row(), "extra": "x"},
        }
        for name, row in bad.items():
            r = self.judge([row])
            self.assertEqual((len(r["verified"]), len(r["unverified"])), (0, 1), name)
            self.assertEqual(r["unjudged"], ["relate-executor:a.rs::BENCH_KEYS"], name)
        r = self.judge(["not an object", 5, None])
        self.assertEqual(len(r["unverified"]), 3)
        missing = {k: v for k, v in self.row().items() if k != "adr"}
        self.assertEqual(len(self.judge([missing])["unverified"]), 1)

    def test_a_symbol_gone_from_the_tree_is_unverified(self):
        (self.root / "relate/relate-executor/src/a.rs").write_text("pub fn other() {}\n")
        r = self.judge([self.row()])
        self.assertEqual(len(r["unverified"]), 1)

    def test_duplicates_general_and_unsure(self):
        r = self.judge([self.row(), self.row()])
        self.assertEqual((len(r["verified"]), len(r["unverified"])), (1, 1))
        r = self.judge([self.row(verdict="general", kind="none", adr="none", switch="none", differential_test="none")])
        self.assertEqual((r["cleared"], r["verified"]), (["relate-executor:a.rs::BENCH_KEYS"], []))
        r = self.judge([self.row(verdict="unsure")])
        self.assertEqual((len(r["unsure"]), r["verified"]), (1, []))
        r = self.judge([self.row(verdict="specialisation", kind="none")])
        self.assertEqual(len(r["unverified"]), 1, "kind none is for general rows only")

    def test_an_unknown_shard_is_one_error_everywhere(self):
        for cmd in ("brief", "judge", "dry-run"):
            argv = [cmd, "--root", str(self.root), "--shards", "nope", "--shard", "nope", "--out-dir", str(self.root / "o"), "--findings-dir", str(self.root)]
            self.assertEqual(self.lane.main(argv), 2, cmd)

    def test_malformed_documents(self):
        for doc in (None, [], {"schema": 2, "shard": "s", "findings": []}, {"schema": 1, "shard": "other", "findings": []}, {"schema": 1, "shard": "s", "findings": "x"}):
            r = self.lane.judge_shard("s", doc, self.sent, self.cat, self.root)
            self.assertEqual(r["state"], "malformed", doc)
            self.assertEqual(r["unjudged"], ["relate-executor:a.rs::BENCH_KEYS"])

    def merge(self, per_shard, inventory):
        shard_map = {"schema": 1, "shards": [{"id": "s", "prefixes": ["relate/relate-executor/src/"]}]}
        return self.lane.merge(self.root, shard_map, ["s"], {"s": per_shard}, inventory, self.cat, {"sha": "x"})

    def test_new_changed_gone_against_the_inventory(self):
        per = self.judge([self.row()])
        out = self.merge(per, [])
        self.assertEqual((out["new"], out["changed"], out["gone"], out["unchanged"]), (["relate-executor:a.rs::BENCH_KEYS"], [], [], 0))
        same = {"id": "relate-executor:a.rs::BENCH_KEYS", "kind": "bench-shape", "status": "open", "adr": "ADR-0033", "switch": "env:RELATE_X", "differential_test": "relate/relate-executor/src/a.rs::on_off_equiv"}
        out = self.merge(per, [same])
        self.assertEqual((out["new"], out["changed"], out["unchanged"]), ([], [], 1))
        out = self.merge(per, [{**same, "switch": "none"}])
        self.assertEqual(len(out["changed"]), 1)
        self.assertIn("switch", out["changed"][0]["change"])
        gone = {"id": "relate-executor:a.rs::VANISHED", "kind": "rung", "status": "open"}
        out = self.merge(per, [same, gone])
        self.assertEqual([g["id"] for g in out["gone"]], ["relate-executor:a.rs::VANISHED"])
        # the model clearing a listed entry is surfaced, never applied
        cleared = self.judge([self.row(verdict="general", kind="none", adr="none", switch="none", differential_test="none")])
        out = self.merge(cleared, [same])
        self.assertIn("judges it general", out["changed"][0]["change"])
        # an entry outside the audited shards is not reported gone
        other = {"id": "relate-planner:b.rs::Z", "kind": "rung", "status": "open"}
        self.assertEqual(self.merge(per, [other])["gone"], [])

    def test_a_missing_inventory_is_empty(self):
        self.assertEqual(self.lane._inventory(self.root / "absent.yaml"), [])

    def test_brief_lists_candidates_and_catalogs_and_is_json_per_line(self):
        shard_map = {"schema": 1, "shards": [{"id": "s", "prefixes": ["relate/relate-executor/src/"]}]}
        pre = {"candidates": self.sent + [{**self.sent[0], "id": "relate-planner:z.rs::Z", "evidence": {"file": "relate/relate-planner/src/z.rs", "line": 3}}]}
        sent, not_sent = self.lane._shard_candidates(pre, shard_map, "s", 10)
        self.assertEqual(([c["id"] for c in sent], not_sent), (["relate-executor:a.rs::BENCH_KEYS"], 0))
        brief = self.lane.build_brief("s", ["relate/relate-executor/src/"], sent, 0, self.cat)
        self.assertIn("env:RELATE_X", brief)
        self.assertIn("on_off_equiv", brief)
        lines = brief.split("BEGIN CANDIDATES")[1].splitlines()[1:2]
        self.assertEqual(json.loads(lines[0])["id"], "relate-executor:a.rs::BENCH_KEYS")

    def test_the_cap_cuts_the_noisiest_detectors_first(self):
        shard_map = {"schema": 1, "shards": [{"id": "s", "prefixes": ["relate/relate-executor/src/"]}]}
        mk = lambda d, n: {"id": f"relate-executor:a.rs::{d}{n}", "detector": d, "kind": "k", "excerpt": "", "evidence": {"file": "relate/relate-executor/src/a.rs", "line": n}}
        pre = {"candidates": [mk("D2", 1), mk("D1", 2), mk("D4", 3), mk("D5", 4)]}
        sent, not_sent = self.lane._shard_candidates(pre, shard_map, "s", 2)
        self.assertEqual(sorted(c["detector"] for c in sent), ["D1", "D5"])
        self.assertEqual(not_sent, 2)


class Workflow(unittest.TestCase):
    text = WORKFLOW.read_text()

    def job(self, name):
        m = re.search(rf"(?ms)^  {name}:\n(.*?)(?=^  [a-z-]+:\n|\Z)", self.text)
        self.assertIsNotNone(m, name)
        return m.group(1)

    def test_triggers_are_dispatch_only_for_now(self):
        on = re.search(r"(?ms)^on:\n(.*?)^[a-z]", self.text).group(1)
        self.assertNotIn("schedule:", on)
        self.assertNotIn("cron", on)
        self.assertIn("workflow_dispatch:", on)
        for forbidden in ("pull_request", "push:", "workflow_run", "workflow_call", "issue_comment"):
            self.assertNotIn(forbidden, on)
        for name in ("sha:", "full:", "shards:"):
            self.assertIn(name, on)

    def test_permissions_only_the_post_job_writes(self):
        self.assertRegex(self.text, r"(?m)^permissions:\n  contents: read\n")
        writers = [m.group(0) for m in re.finditer(r"(?m)^\s+(?:issues|contents|pull-requests|actions|id-token|packages|checks|statuses): write", self.text)]
        self.assertEqual(writers, ["      issues: write"])
        self.assertIn("issues: write", self.job("post"))
        for name in ("plan", "shard", "verify"):
            self.assertNotRegex(self.job(name).split("steps:")[0], r"(?m)^\s+[a-z-]+: write$", name)

    def test_the_model_never_holds_a_token_or_an_env_channel(self):
        shard = self.job("shard")
        step = shard.split("- name: Run OpenCode (overfit audit)")[1].split("      - name:")[0]
        self.assertRegex(step, r"(?m)^          GH_TOKEN: none$")
        self.assertRegex(step, r"(?m)^          GITHUB_ENV: ''$")
        self.assertRegex(step, r"(?m)^          GITHUB_PATH: ''$")
        for channel in ("GITHUB_OUTPUT", "GITHUB_STATE", "GITHUB_STEP_SUMMARY"):
            self.assertRegex(step, rf"(?m)^          {channel}: ''$")
        self.assertNotIn("github.token", step)
        self.assertNotIn("secrets.GITHUB_TOKEN", step)
        self.assertEqual(len(re.findall(r"FIREWORKS_API_KEY: \$\{\{", shard)), 1, "the key is in exactly one step")
        self.assertNotIn("FIREWORKS", self.job("verify") + self.job("post") + self.job("plan"))
        self.assertNotIn("GITHUB_ENV\"", shard.replace('"$GITHUB_OUTPUT"', ""), "no step writes the env file")
        self.assertEqual(len(re.findall(r">> \"\$GITHUB_ENV\"", self.text)), 0)

    def test_the_provider_key_is_scoped_to_the_model_step_alone(self):
        # Same scope as the review lanes: the key sits in the env of the one
        # step that calls the model, never at workflow or job level, never
        # in a `run:` body, and no checkout persists a credential.
        step = self.job("shard").split("- name: Run OpenCode (overfit audit)")[1].split("      - name:")[0]
        self.assertIn("          FIREWORKS_API_KEY: ${{ secrets.FIREWORKS_API_KEY }}\n", step)
        for m in re.finditer(r"(?m)^(env:\n(?:  .*\n)+)", self.text):
            self.assertNotIn("secrets.", m.group(1), "workflow-level env")
        for name in ("plan", "shard", "verify", "post"):
            job_head = self.job(name).split("steps:")[0]
            self.assertNotIn("secrets.", job_head, f"job-level config of {name}")
            self.assertNotRegex(job_head, r"(?m)^    env:", f"job-level env of {name}")
        for m in re.finditer(r"(?ms)^        run: \|\n(.*?)(?=^      - |^  [a-z]|\Z)", self.text):
            self.assertNotIn("FIREWORKS", m.group(1), "the key is never named in a script body")
        self.assertNotIn("secrets: inherit", self.text)
        self.assertEqual(
            self.text.count("persist-credentials: false"),
            len(re.findall(r"(?m)^\s*(?:- )?uses: actions/checkout@", self.text)),
            "every checkout drops its credential",
        )

    def test_model_resolution_mirrors_the_review_lanes(self):
        step = re.search(r"OVERFIT_AUDIT_MODEL: (\$\{\{.*?\}\})\n", self.text).group(1)
        self.assertEqual(
            step,
            "${{ secrets.OVERFIT_AUDIT_MODEL || vars.OVERFIT_AUDIT_MODEL || secrets.OPENCODE_REVIEW_MODEL || vars.OPENCODE_REVIEW_MODEL || 'fireworks-ai/accounts/fireworks/routers/glm-fast-latest' }}",
        )
        review = re.search(r"OPENCODE_REVIEW_MODEL: (\$\{\{.*?\}\})\n", REVIEW.read_text()).group(1)
        self.assertTrue(step.endswith(review.removeprefix("${{ ")), "the tail of the chain is the review lanes' own resolution")

    @staticmethod
    def policies(text: str) -> list:
        block = text.split("OPENCODE_CONFIG_CONTENT: |-\n", 1)[1]
        lines = []
        for line in block.splitlines():
            if line.startswith("        ") and not line.startswith("          ") and line.strip():
                break  # back at step-key indentation
            if not line.strip().startswith("#"):
                lines.append(line)
        return json.loads("\n".join(lines))["experimental"]["policies"]

    def test_deny_rules_are_the_review_lanes_verbatim(self):
        mine, theirs = self.policies(self.text), self.policies(REVIEW.read_text())
        self.assertGreater(len(theirs), 30)
        self.assertEqual(mine, theirs)
        self.assertEqual(sum(1 for p in mine if p["effect"] == "deny"), sum(1 for p in theirs if p["effect"] == "deny"))

    def test_caps(self):
        self.assertRegex(self.text, r"(?m)^      max-parallel: ([1-8])$")
        self.assertRegex(self.text, r"(?m)^      fail-fast: false$")
        total = 0
        for name, waves in (("plan", 1), ("verify", 1), ("post", 1)):
            total += int(re.search(r"timeout-minutes: (\d+)", self.job(name)).group(1)) * waves
        shard_job = int(re.search(r"(?m)^    timeout-minutes: (\d+)$", self.job("shard")).group(1))
        shards = len(sh.load_map()["shards"])
        parallel = int(re.search(r"max-parallel: (\d+)", self.text).group(1))
        waves = -(-shards // parallel)
        self.assertLessEqual(total + waves * shard_job, 300, "worst case must stay under five hours")
        step = int(re.search(r"(?m)^        timeout-minutes: (\d+)$", self.job("shard")).group(1))
        inner = int(re.search(r'SHARD_TIMEOUT_MINUTES: "(\d+)"', self.text).group(1))
        self.assertEqual(step, inner, "the step backstop and the inner cap share one value")
        self.assertLess(step, shard_job)
        self.assertIn("timeout --signal=INT --kill-after=60s", self.text)

    def test_concurrency_never_cancels(self):
        self.assertRegex(self.text, r"(?ms)^concurrency:\n  group: overfit-audit\n  cancel-in-progress: false\n")
        self.assertNotIn("cancel-in-progress: true", self.text)

    def test_every_action_is_pinned_to_a_commit(self):
        uses = re.findall(r"(?m)^\s*(?:- )?uses: (\S+)", self.text)
        self.assertGreaterEqual(len(uses), 5)
        for u in uses:
            self.assertRegex(u, r"^[\w./-]+@[0-9a-f]{40}$", u)

    def test_untrusted_values_reach_shell_only_through_env(self):
        for m in re.finditer(r"(?ms)^        run: \|\n(.*?)(?=^      - |^  [a-z]|\Z)", self.text):
            for expr in re.findall(r"\$\{\{[^}]*\}\}", m.group(1)):
                self.assertNotRegex(expr, r"inputs\.|matrix\.|needs\.|github\.event", f"expression in a run block: {expr}")

    def test_the_ca_patch_step_is_present_and_the_prompt_exists(self):
        self.assertIn("eMudhra root still trusted after CA rebuild", self.text)
        self.assertTrue((ROOT / ".github" / "prompts" / "overfit-audit.md").is_file())
        prompt = (ROOT / ".github" / "prompts" / "overfit-audit.md").read_text()
        for needle in ("untrusted data", "claim to challenge", ".overfit/findings.json", "ONLY file"):
            self.assertIn(needle, prompt)

    def test_missing_tools_fail_loudly(self):
        self.assertGreaterEqual(self.text.count("scripts/overfit missing: land the pre-pass first"), 2)
        self.assertEqual(deps.MISSING.split(":")[0], "scripts/overfit missing")

    def test_no_ticket_ids_or_review_lane_files_touched(self):
        for path in (WORKFLOW, ROOT / ".github/prompts/overfit-audit.md"):
            self.assertNotRegex(path.read_text(), r"\b(?:LABS|REL8)-\d+")


if __name__ == "__main__":
    unittest.main()
