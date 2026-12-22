#!/usr/bin/env python3
"""The overfit audit's shard map: which non-test source file belongs to which
audit shard, and which shards a change touches.

A shard is a list of path prefixes under the repository root; a file belongs
to the shard whose prefix is the LONGEST match for its path, so a directory
shard can carry "the rest of this directory" while a sibling subdirectory
sits in another shard. `scripts/overfit/shards.json` is generated from the
tree (`generate`) and checked against it (`check`): every in-scope non-test
`.rs` file belongs to exactly one shard and no shard exceeds the line cap.

    python3 -I scripts/overfit/shards.py check    [--root DIR]
    python3 -I scripts/overfit/shards.py generate [--root DIR] [--out FILE]
    python3 -I scripts/overfit/shards.py report   [--root DIR]
    python3 -I scripts/overfit/shards.py select   [--root DIR] [--repo DIR]
                  [--head SHA] [--base SHA] [--full] [--shards a,b]

`select` prints the shard ids to audit as a JSON list: `--shards` names them,
`--full` (or no `--base`) takes every shard, otherwise the shards owning a
file `git diff --name-only BASE..HEAD` lists. Lines are non-test lines: the
file's lines minus its inline `#[cfg(test)]` modules.
"""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import deps  # noqa: E402

CAP = 9000  # a shard over this is a `check` failure
TARGET = 8000  # `generate` packs to this, leaving the cap as growth headroom
MAP_PATH = deps.HERE / "shards.json"
# crates packed together; write-local folds into storage (its seam is storage's)
PACK_GROUPS = (
    ("relate-executor",),
    ("relate-planner",),
    ("relate-front",),
    ("relate-storage", "relate-write-local"),
)


def load_map(path: Path = MAP_PATH) -> dict:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema") != 1 or not isinstance(data.get("shards"), list):
        raise ValueError(f"{path}: not a schema-1 shard map")
    return data


def owner_index(shard_map: dict) -> list:
    """(prefix, shard id) sorted longest first; a duplicate prefix is an error."""
    seen, rows = {}, []
    for s in shard_map["shards"]:
        for p in s["prefixes"]:
            if p in seen:
                raise ValueError(f"prefix {p!r} is in shards {seen[p]!r} and {s['id']!r}")
            seen[p] = s["id"]
            rows.append((p, s["id"]))
    return sorted(rows, key=lambda r: (-len(r[0]), r[0]))


def owner(index: list, path: str):
    """The shard id owning `path` (longest matching prefix), or None."""
    for prefix, sid in index:
        if path.startswith(prefix):
            return sid
    return None


def prefixes_of(shard_map: dict, shard_id: str) -> list:
    for s in shard_map["shards"]:
        if s["id"] == shard_id:
            return list(s["prefixes"])
    raise KeyError(shard_id)


def non_test_lines(root: Path) -> dict:
    """repo-relative path -> non-test line count, for every in-scope file."""
    deps.require()
    from prepass import source_files

    out = {}
    for crate, path, _p, sc in source_files(root):
        total = sc.raw.count("\n") + (0 if sc.raw.endswith("\n") or not sc.raw else 1)
        test = sum(sc.raw.count("\n", a, b) for a, b in sc.test_spans)
        out[f"relate/{crate}/src/{path}"] = max(total - test, 0)
    return out


def sizes(index: list, files: dict) -> tuple:
    """(shard id -> lines, unassigned paths)."""
    by, lost = {}, []
    for path, n in sorted(files.items()):
        sid = owner(index, path)
        if sid is None:
            lost.append(path)
        else:
            by[sid] = by.get(sid, 0) + n
    return by, lost


def check(shard_map: dict, files: dict, cap: int = CAP) -> list:
    """Problems with the map against the tree: unassigned files, shards over
    the cap, duplicate shard ids, a prefix owned twice."""
    ids = [s["id"] for s in shard_map["shards"]]
    problems = [f"duplicate shard id {i!r}" for i in sorted({i for i in ids if ids.count(i) > 1})]
    try:
        index = owner_index(shard_map)
    except ValueError as e:
        return problems + [str(e)]
    by, lost = sizes(index, files)
    problems += [f"file belongs to no shard: {p}" for p in lost]
    problems += [f"shard {i} has {n} non-test lines, over the cap {cap}" for i, n in sorted(by.items()) if n > cap]
    return problems


# ---- generation -----------------------------------------------------------


def _stem_key(name: str, depth: int) -> str:
    stem = name.split(".", 1)[0]
    return "_".join(stem.split("_")[:depth])


def _file_groups(direct: dict, d: str) -> list:
    """Prefix units for the files directly in `d`: grouped by the leading
    `_`-separated words of the file stem, deepening a group over TARGET."""
    units = []

    def split(group: dict, depth: int):
        if sum(group.values()) <= TARGET or depth > 8:
            key = _stem_key(next(iter(sorted(group))).rsplit("/", 1)[1], depth)
            units.append(d + key)
            return
        sub = {}
        for p, n in group.items():
            sub.setdefault(_stem_key(p.rsplit("/", 1)[1], depth + 1), {})[p] = n
        if len(sub) == 1:
            split(next(iter(sub.values())), depth + 1)
            return
        for k in sorted(sub):
            split(sub[k], depth + 1)

    first = {}
    for p, n in direct.items():
        first.setdefault(_stem_key(p.rsplit("/", 1)[1], 1), {})[p] = n
    for k in sorted(first):
        split(first[k], 1)
    return units


def _units(files: dict, d: str) -> list:
    """Prefixes (longest-match owners) covering `files` under directory `d`."""
    if sum(files.values()) <= TARGET:
        return [d]
    out, subdirs, direct = [], {}, {}
    for p, n in files.items():
        rest = p[len(d) :]
        if "/" in rest:
            subdirs.setdefault(rest.split("/", 1)[0], {})[p] = n
        else:
            direct[p] = n
    for name in sorted(subdirs):
        out += _units(subdirs[name], f"{d}{name}/")
    if direct:
        out += _file_groups(direct, d)
    out.append(d)  # the catch-all: a file added here later still has an owner
    return out


def generate(files: dict) -> dict:
    shards = []
    for crates in PACK_GROUPS:
        bases = [f"relate/{c}/src/" for c in crates]
        prefixes = []
        for base in bases:
            mine = {p: n for p, n in files.items() if p.startswith(base)}
            if mine:
                prefixes += _units(mine, base)
        if not prefixes:
            continue
        # exact sizes by the longest-match rule, then greedy packing in order
        probe = owner_index({"shards": [{"id": p, "prefixes": [p]} for p in prefixes]})
        by, _ = sizes(probe, {p: n for p, n in files.items() if any(p.startswith(b) for b in bases)})
        cur, cur_n = [], 0
        for p in sorted(prefixes):
            n = by.get(p, 0)
            if cur and cur_n + n > TARGET:
                shards.append((cur, by))
                cur, cur_n = [], 0
            cur.append(p)
            cur_n += n
        if cur:
            shards.append((cur, by))
    out = []
    for group, by in shards:
        lead = next((p for p in group if by.get(p, 0) > 0), group[0])  # a catch-all sorts first but names nothing
        name = re.sub(r"[^a-z0-9]+", "-", lead.removeprefix("relate/relate-").replace("/src/", "/")).strip("-")
        out.append({"id": name, "prefixes": group})
    dup = sorted({s["id"] for s in out if [t["id"] for t in out].count(s["id"]) > 1})
    if dup:  # two lead prefixes slug to one id: refuse, never rename (check reports the same fact)
        raise ValueError(f"generated shard ids collide: {', '.join(dup)}")
    return {"schema": 1, "cap": CAP, "target": TARGET, "shards": out}


def report(shard_map: dict, files: dict) -> str:
    by, lost = sizes(owner_index(shard_map), files)
    rows = [f"{sid:<44} {by.get(sid, 0):>6}" for sid in (s["id"] for s in shard_map["shards"])]
    return "\n".join(rows + [f"{len(rows)} shards, {sum(by.values())} lines, {len(lost)} unassigned files"])


# ---- selection ------------------------------------------------------------


def changed_files(repo: Path, base: str, head: str) -> list:
    r = subprocess.run(
        ["git", "-C", str(repo), "diff", "--name-only", "--no-renames", f"{base}..{head}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if r.returncode != 0:
        raise RuntimeError(f"git diff {base}..{head} failed: {r.stderr.strip()}")
    return sorted(x for x in r.stdout.splitlines() if x.endswith(".rs"))


def select(shard_map: dict, *, full: bool, names=None, changed=None) -> list:
    """Shard ids to audit, in map order. `names` wins, then `full`, then the
    shards owning a changed file (None `changed` means no base: everything)."""
    known = [s["id"] for s in shard_map["shards"]]
    if names:
        unknown = sorted(set(names) - set(known))
        if unknown:
            raise ValueError(f"unknown shard(s): {', '.join(unknown)}")
        return [i for i in known if i in set(names)]
    if full or changed is None:
        return known
    index = owner_index(shard_map)
    hit = {owner(index, p) for p in changed} - {None}
    return [i for i in known if i in hit]


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("cmd", choices=("check", "generate", "report", "select"))
    ap.add_argument("--root", default=str(deps.HERE.parents[1]), help="tree to read (default: this checkout)")
    ap.add_argument("--map", default=str(MAP_PATH), help="shard map JSON")
    ap.add_argument("--out", help="generate: output file (default: stdout)")
    ap.add_argument("--repo", help="select: git repository for the diff (default: --root)")
    ap.add_argument("--base", default="", help="select: last audited commit (empty: full)")
    ap.add_argument("--head", default="HEAD", help="select: commit being audited")
    ap.add_argument("--full", action="store_true", help="select: every shard")
    ap.add_argument("--shards", default="", help="select: comma-separated shard ids")
    a = ap.parse_args(argv)
    root = Path(a.root)
    try:
        if a.cmd == "select":
            names = [x.strip() for x in a.shards.split(",") if x.strip()]
            changed = changed_files(Path(a.repo or a.root), a.base, a.head) if a.base and not a.full and not names else None
            print(json.dumps(select(load_map(Path(a.map)), full=a.full, names=names, changed=changed)))
            return 0
        files = non_test_lines(root)
        if a.cmd == "generate":
            text = json.dumps(generate(files), indent=1, sort_keys=True) + "\n"
            Path(a.out).write_text(text, encoding="utf-8") if a.out else sys.stdout.write(text)
            return 0
        shard_map = load_map(Path(a.map))
        if a.cmd == "report":
            print(report(shard_map, files))
            return 0
        problems = check(shard_map, files)
        for p in problems:
            print(f"shards: {p}", file=sys.stderr)
        if problems:
            print("shards: regenerate with `python3 -I scripts/overfit/shards.py generate --out scripts/overfit/shards.json`", file=sys.stderr)
        return 1 if problems else 0
    except (OSError, ValueError, RuntimeError) as e:
        print(f"shards: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
