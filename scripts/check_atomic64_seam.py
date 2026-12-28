#!/usr/bin/env python3
"""Guard: engine code takes 64-bit atomics from the relate-core seam.

ESP-IDF and other 32-bit-atomics targets have no `std::sync::atomic::AtomicU64`
or `AtomicI64`: engine code (`relate/*`) imports them from
`relate_core::atomic64` (ADR-1026), which re-exports std's types where they
exist. A direct std import compiles on native and breaks the ESP-IDF build.
Clippy cannot enforce this (on native the seam is std's type and a re-export
resolves to its original path), so this scans the source text.

Refused, in any file under relate/*/ except the seam itself: any path that
RESOLVES to `std::sync::atomic::AtomicU64` / `AtomicI64` (or the `core::`
spelling). The scan reads each `use` tree, expands braces, `self` and `as`,
binds every imported name to its full path, and then resolves every path in
the code through those bindings, so these all count:
  * `use std::sync::atomic::AtomicU64;` and a fully qualified path in code;
  * a braced or nested tree: `use std::{sync::atomic::{AtomicU64, Ordering}, fmt};`,
    `use std::sync::{atomic::AtomicI64, Arc};`;
  * a module import then a qualified use: `use std::sync::atomic;` ...
    `atomic::AtomicU64`, also `use std::sync::atomic as a;` and
    `use std::sync::{self, ..}` ... `sync::atomic::AtomicU64`;
  * a glob of the module (`use std::sync::atomic::*;`) in a file that names a
    64-bit atomic.

Usage: check_atomic64_seam.py [ROOT]   (ROOT defaults to the repo root)
Exit 0 clean, 1 with one line per finding on stderr.
"""
import os
import re
import sys
import remediation

SEAM = os.path.join("relate", "relate-core", "src", "atomic64.rs")
WIDE = r"Atomic(?:U|I)64"
WIDE_NAME = re.compile(r"\b" + WIDE + r"\b")
WIDE_FULL = re.compile("^" + WIDE + "$")
STD_ROOTS = ("std", "core")
USE_STMT = re.compile(r"\buse\b([^;]*);", re.S)
TOKEN = re.compile(r"::|[{},*]|[A-Za-z_][A-Za-z0-9_]*")
CODE_PATH = re.compile(r"(?<![A-Za-z0-9_:])(?:::)?([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*)")


def strip_comments(text):
    """Blank `//` and `/* */` comments (keeping line numbers) so prose that
    names the forbidden path does not trip the scan; strings are left alone."""
    blank = lambda m: re.sub(r"[^\n]", " ", m.group(0))
    return re.sub(r"//[^\n]*|/\*.*?\*/", blank, text, flags=re.S)


def parse_use_tree(tokens, prefix, bindings, globs):
    """Consume one use-tree item from `tokens` (a list used as a queue):
    `path [:: {list} | :: *] [as alias]`, appending (local name, full path)
    to `bindings` and glob prefixes to `globs`. A `self` leaf binds the
    prefix's last segment."""
    path = list(prefix)
    self_leaf = False
    while tokens and tokens[0] not in (",", "}"):
        tok = tokens.pop(0)
        if tok == "::":
            continue
        if tok == "{":
            while tokens and tokens[0] != "}":
                parse_use_tree(tokens, path, bindings, globs)
                if tokens and tokens[0] == ",":
                    tokens.pop(0)
            if tokens:
                tokens.pop(0)
            return
        if tok == "*":
            globs.append(tuple(path))
            return
        if tok == "as":
            if tokens:
                bindings.append((tokens.pop(0), tuple(path)))
            return
        if tok == "self":
            self_leaf = True
            continue
        path.append(tok)
    if path and (len(path) > len(prefix) or self_leaf):
        bindings.append((path[-1], tuple(path)))


def use_bindings(text):
    """Every import in `text` as ({local name: [full paths it binds]}, [glob prefixes],
    [(start, end, full paths imported)])."""
    names, globs, uses = {}, [], []
    for m in USE_STMT.finditer(text):
        body = m.group(1)
        tokens = TOKEN.findall(body)
        if tokens and tokens[0] == "::":
            tokens.pop(0)
        found, found_globs = [], []
        parse_use_tree(tokens, [], found, found_globs)
        for local, full in found:
            names.setdefault(local, []).append(full)
        globs.extend(found_globs)
        uses.append((m.start(), m.end(), [full for _l, full in found]))
    return names, globs, uses


def is_wide_std(full):
    return (
        len(full) == 4
        and full[0] in STD_ROOTS
        and full[1:3] == ("sync", "atomic")
        and WIDE_FULL.match(full[3]) is not None
    )


def resolve(segments, names, globs):
    """The full-path candidates a code path can denote through the file's
    imports: its first segment through a binding, or under a glob prefix."""
    first, rest = segments[0], tuple(segments[1:])
    out = [tuple(segments)]
    for full in names.get(first, ()):
        out.append(full + rest)
    for prefix in globs:
        out.append(prefix + tuple(segments))
    return out


def file_hits(text):
    """Offsets in `text` where a 64-bit std atomic is named."""
    names, globs, uses = use_bindings(text)
    hits = []
    for start, end, fulls in uses:
        if any(is_wide_std(full) for full in fulls):
            # A wide full path always spells its name in the use's own text.
            hits.append(WIDE_NAME.search(text, start, end).start())
    code = list(text)
    for start, end, _fulls in uses:
        for i in range(start, end):
            if code[i] != "\n":
                code[i] = " "
    code = "".join(code)
    for m in CODE_PATH.finditer(code):
        segments = m.group(1).split("::")
        # `atomic::AtomicU64::new` names the type at its first wide segment.
        wide = next((i for i, seg in enumerate(segments) if WIDE_FULL.match(seg)), None)
        if wide is None:
            continue
        segments = segments[: wide + 1]
        if any(is_wide_std(full) for full in resolve(segments, names, globs)):
            hits.append(m.start(1))
    return hits


def findings(root):
    out = []
    engine = os.path.join(root, "relate")
    for base, _dirs, files in os.walk(engine):
        if os.sep + "target" + os.sep in base + os.sep:
            continue
        for name in files:
            if not name.endswith(".rs"):
                continue
            path = os.path.join(base, name)
            rel = os.path.relpath(path, root)
            if rel == SEAM:
                continue
            text = strip_comments(open(path, encoding="utf-8").read())
            for pos in sorted(set(file_hits(text))):
                line = text.count("\n", 0, pos) + 1
                out.append(f"{rel}:{line}: 64-bit atomic taken from std; import it from relate_core::atomic64")
    return out


def main(argv):
    root = os.path.abspath(argv[1] if len(argv) > 1 else os.path.join(os.path.dirname(__file__), ".."))
    found = findings(root)
    for line in found:
        print(line, file=sys.stderr)
    if found:
        remediation.emit(
            "64-bit atomics come from the relate-core seam",
            "ADR-1026: ESP-IDF has no std 64-bit atomics; `relate_core::atomic64` is std's types on native and portable-atomic there.",
            "Replace `std::sync::atomic::{AtomicU64, AtomicI64}` with `relate_core::atomic64::{AtomicU64, AtomicI64}` (inside relate-core: `crate::atomic64`). Keep `Ordering` and the other atomics on std.",
            "A host-only crate that never builds for such a target lives outside `relate/*`; if engine code truly cannot use the seam, that is an ADR question for the human driver.",
        )
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
