"""Tests for scripts/api_gate.py (ADR-0960): the published-crate selection (the approval-label
policy is tested in test_label_approval.py).

Run directly: python3 scripts/tests/test_api_gate.py
"""

from __future__ import annotations

import json
import unittest
from pathlib import Path

from script_loader import ROOT, load

gate = load("api_gate", ROOT / "scripts" / "api_gate.py")


def tree(files, renames=None):
    return gate.BaseTree(ref="base", paths=frozenset(files), renames=renames or {}, read=lambda rel: files[rel])


def crate(publish=""):
    return f'[package]\nname = "x"\n{publish}'


class Packages(unittest.TestCase):
    @staticmethod
    def meta(dirs):
        def pkg(name, d):
            return {"name": name, "version": "1.0.0", "id": name, "source": None, "publish": None,
                    "manifest_path": f"/r/{d}/Cargo.toml", "dependencies": [], "targets": [], "features": {}}

        pkgs = [pkg(n, d) for n, d in dirs.items()]
        return json.dumps({"version": 1, "packages": pkgs, "workspace_members": [p["id"] for p in pkgs],
                           "resolve": None, "target_directory": "/r/target", "workspace_root": "/r"})

    def test_the_base_decides_what_is_published(self):
        files = {
            "Cargo.toml": "[workspace]\n",
            "a/Cargo.toml": crate(),
            "c/Cargo.toml": crate("publish = false\n"),
            "d/Cargo.toml": crate('publish = ["alt"]\n'),
        }
        meta = self.meta({"pub": "a", "new": "b", "priv": "c", "other": "d"})
        self.assertEqual(gate.packages_at_base(meta, tree(files), Path("/r")), ["pub"])

    def test_a_head_that_unpublishes_or_moves_a_crate_keeps_it_in_scope(self):
        # HEAD says nothing about publish here (the metadata is the head's); the
        # base declared a published crate that has since moved from old/ to moved/.
        files = {"Cargo.toml": "[workspace]\n", "old/Cargo.toml": crate()}
        meta = self.meta({"mover": "moved"})
        got = gate.packages_at_base(meta, tree(files, {"moved/Cargo.toml": "old/Cargo.toml"}), Path("/r"))
        self.assertEqual(got, ["mover"])

    def test_workspace_inherited_publish(self):
        files = {
            "Cargo.toml": "[workspace.package]\npublish = false\n",
            "a/Cargo.toml": crate("publish.workspace = true\n"),
        }
        self.assertEqual(gate.packages_at_base(self.meta({"a": "a"}), tree(files), Path("/r")), [])
        files["Cargo.toml"] = "[workspace]\n"
        self.assertEqual(gate.packages_at_base(self.meta({"a": "a"}), tree(files), Path("/r")), ["a"])

    def test_an_unknown_publish_shape_is_refused(self):
        files = {"Cargo.toml": "[workspace]\n", "a/Cargo.toml": crate('publish = "yes"\n')}
        with self.assertRaises(gate.ApiGateError):
            gate.packages_at_base(self.meta({"a": "a"}), tree(files), Path("/r"))


class Affected(unittest.TestCase):
    """The crates a change can affect: its owners plus their dependents."""

    @staticmethod
    def meta(edges):
        # edges: name -> [(dep, kind)]; each crate lives in <name>/.
        def pkg(name):
            deps = [{"name": d, "kind": k, "source": None, "req": "*", "features": [], "optional": False,
                     "uses_default_features": True, "target": None, "rename": None, "registry": None}
                    for d, k in edges[name]]
            return {"name": name, "version": "1.0.0", "id": name, "source": None, "publish": None,
                    "manifest_path": f"/r/{name}/Cargo.toml", "dependencies": deps, "targets": [], "features": {}}

        pkgs = [pkg(n) for n in edges]
        return json.dumps({"version": 1, "packages": pkgs, "workspace_members": [p["id"] for p in pkgs],
                           "resolve": None, "target_directory": "/r/target", "workspace_root": "/r"})

    def hit(self, paths):
        edges = {"core": [], "mid": [("core", None)], "top": [("mid", "build")], "tool": [("core", "dev")], "lone": []}
        return gate.affected_packages(self.meta(edges), paths, Path("/r"))

    def test_a_change_reaches_its_dependents_not_its_dependencies(self):
        self.assertEqual(self.hit(["mid/src/lib.rs"]), {"mid", "top"})

    def test_a_leaf_change_reaches_every_dependent_transitively(self):
        self.assertEqual(self.hit(["core/src/x.rs"]), {"core", "mid", "top"})

    def test_a_dev_edge_does_not_propagate(self):
        self.assertNotIn("tool", self.hit(["core/src/x.rs"]))

    def test_files_outside_every_crate_affect_nothing(self):
        self.assertEqual(self.hit(["docs/a.md", "scripts/x.py", "Cargo.lock"]), set())

    def test_a_sibling_directory_sharing_a_prefix_is_not_the_crate(self):
        self.assertEqual(self.hit(["core-extra/x.rs"]), set())

    def test_root_manifest_and_toolchain_affect_every_crate(self):
        everything = {"core", "mid", "top", "tool", "lone"}
        self.assertEqual(self.hit(["Cargo.toml"]), everything)
        self.assertEqual(self.hit(["rust-toolchain.toml"]), everything)


class AuthorWindow(unittest.TestCase):
    """ADR-1017: the author's own label counts until SELF_APPROVAL_UNTIL, and only here."""

    def verdict_kwargs(self, module, argv):
        seen = {}

        def fake(repo, pr, label, **kwargs):
            seen.update(kwargs)
            return True

        original = module.approval_verdict
        module.approval_verdict = fake
        try:
            gate.cmd_approval(argv)
        finally:
            module.approval_verdict = original
        return seen

    def test_the_api_gate_passes_its_window(self):
        import argparse

        seen = self.verdict_kwargs(gate, argparse.Namespace(repo="o/r", pr=1, label=gate.APPROVAL_LABEL))
        self.assertEqual(seen.get("author_may_approve_until"), gate.SELF_APPROVAL_UNTIL)
        self.assertEqual(gate.SELF_APPROVAL_UNTIL, "2027-01-04T00:00:00Z")

    def test_no_other_gate_passes_a_window(self):
        for path in sorted((ROOT / "scripts").rglob("*.py")) + sorted((ROOT / ".github").rglob("*.py")):
            if path.name in ("api_gate.py", "label_approval.py") or "tests" in path.parts:
                continue
            self.assertNotIn("author_may_approve_until", path.read_text(), f"{path}: the author window is the API-break gate's alone (ADR-1017)")


if __name__ == "__main__":
    unittest.main()
