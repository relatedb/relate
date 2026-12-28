"""Steady client work does not grow the process (ADR-1062).

Four cycles a client repeats (open, query and close a connection; a read; a
create-and-delete write; a refused statement) run in rounds after a warm-up.
``sys.getallocatedblocks()`` is the interpreter's own count of live blocks,
exact and deterministic: a cursor, row or exception the binding keeps alive
moves it, so it must not move across the rounds (allowance zero). The engine's
own heap is not visible to it; the resident set is too noisy to gate on.
"""

import gc
from array import array
import sys

import pytest

import relate

WARM = 200
ROUNDS = 8
CYCLES_PER_ROUND = 100


def _open_query_close():
    conn = relate.connect(":memory:")
    conn.execute("CREATE (:T {p: 1})").fetchall()
    conn.execute("MATCH (n:T) RETURN n.p").fetchall()
    conn.close()


def _read(conn):
    conn.execute("MATCH (n:N) WHERE n.p % 7 = 0 RETURN n.p").fetchall()


def _write(conn):
    conn.execute("CREATE (n:Tmp {p: 1}) WITH n DELETE n").fetchall()


def _refused(conn):
    with pytest.raises(relate.Error):
        conn.execute("THIS IS NOT CYPHER").fetchall()


CASES = {
    "open, query and close a connection": lambda conn: _open_query_close(),
    "a read statement": _read,
    "a write statement that creates and deletes": _write,
    "a statement the engine refuses": _refused,
}


def _series(cycle):
    """Allocated blocks after each round of ``cycle``."""
    conn = relate.connect(":memory:")
    conn.executemany("CREATE (:N {p: $p})", [{"p": i} for i in range(1000)])
    for _ in range(WARM):
        cycle(conn)
    # An ``array`` keeps raw machine integers: a list of readings would hold one new int object per
    # round and read as a leak of one block a round; it is preallocated so it never grows.
    blocks = array("q", [0] * ROUNDS)
    for r in range(ROUNDS):
        for _ in range(CYCLES_PER_ROUND):
            cycle(conn)
        gc.collect()
        blocks[r] = sys.getallocatedblocks()
    conn.close()
    return blocks


def test_the_judge_reads_a_seeded_leak_red():
    kept = []

    def leak(conn):
        kept.append(conn.execute("MATCH (n:N) RETURN n.p"))

    blocks = _series(leak)
    assert blocks[-1] > blocks[0], "a cursor kept alive did not move the block count: the judge is blind"


@pytest.mark.parametrize("name", list(CASES))
def test_steady_work_does_not_grow_the_process(name):
    blocks = _series(CASES[name])
    assert blocks[-1] == blocks[0], (
        f"{name}: live Python blocks moved {blocks[0]} -> {blocks[-1]} across the rounds {list(blocks)}. "
        "A cursor, row or exception the binding keeps alive survives its work (ADR-1062); "
        "fix what is retained, never widen the allowance; escalate a leak you cannot fix."
    )
