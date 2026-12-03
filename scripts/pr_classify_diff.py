"""The classifier's diff layer — the family's lowest layer.

The patch is cut into per-file `Section`s here, parsed at cut time, and
the family's typed error (`ClassifyError`) lives here so every layer
imports it downward. Nothing else: the budget and state assembly live in
`pr_classify_state`, above the transport.
"""

from __future__ import annotations

import re
from typing import NamedTuple

# The one home of the diff header token: every consult — the cut's
# anchor, the prefix check, the prefix slice — reads this constant.
DIFF_HEADER = "diff --git "
# Zero-width at each header line start, so every chunk keeps its own
# header and the section text stays verbatim.
_CHUNK_BOUNDARY = re.compile(rf"(?m)(?=^{re.escape(DIFF_HEADER)})")
# A hunk starts at a line start; the header region ends there.
_HUNK_BOUNDARY = re.compile(r"(?m)^@@")


class ClassifyError(Exception):
    """Typed failure — never a silent fallback over malformed payloads.

    Lives in this, the family's lowest layer, so every layer imports it
    downward: the diff cut raises it first, the transport and the policy
    raise it too."""


class Section(NamedTuple):
    """One per-file diff section: its new path, its raw text, and whether
    its header region carries `deleted file mode` — structure decided once
    at cut time, never re-scanned from the text."""

    path: str
    text: str
    deleted: bool


def _header_path(chunk: str) -> str:
    """The new path from the first line of a header-led chunk — bare
    sides only: git C-quotes a side that needs it, and C-quoted text is
    never read as a path (adr_lib's recorded rule), so a quoted side is
    a typed refusal, never a mis-decoded path. The header token itself
    has one home, DIFF_HEADER."""
    header = chunk.split("\n", 1)[0]
    if not header.startswith(DIFF_HEADER):
        raise ClassifyError(f"unparseable diff header: {header!r}")
    rest = header[len(DIFF_HEADER):]
    if '"' in rest:
        raise ClassifyError(f"quoted diff header side is not decoded: {header!r}")
    if " b/" not in rest:
        raise ClassifyError(f"diff header names no new path: {header!r}")
    return rest.split(" b/", 1)[1].strip()


def _header_region(chunk: str) -> str:
    """The chunk's structural header — everything before its first hunk,
    anchored at a line start like the chunk cut; the only region where
    the deleted-file marker counts."""
    return _HUNK_BOUNDARY.split(chunk, maxsplit=1)[0]


def split_sections(patch: str) -> list[Section]:
    """One Section per file, cut only at real header lines and parsed at
    cut time, so a section's path and deletedness are facts, never
    re-parses. The cut anchors the header marker at a line start, so a
    hunk-content line quoting it (a test fixture, a docstring — this
    family's own patch was the first in the repository to carry them)
    stays inside its chunk; the deleted marker only counts in the
    chunk's header region, before the first hunk."""
    parts = _CHUNK_BOUNDARY.split(patch)
    if parts[0].strip():
        first = parts[0].splitlines(keepends=True)[0]
        raise ClassifyError(f"patch content before any diff header: {first!r}")
    return [
        Section(
            path=_header_path(chunk),
            text=chunk,
            deleted="deleted file mode" in _header_region(chunk),
        )
        for chunk in parts[1:]
    ]
