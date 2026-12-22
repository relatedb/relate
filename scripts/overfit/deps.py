"""The one import seam to the deterministic pre-pass tools.

The lane scripts build on `prepass.py`, `catalogs.py`, `verify.py` and
`miniyaml.py` of the same directory. They are one change away from this
one in history, so a tree that lacks them fails here, loudly and with one
message, instead of as an ImportError inside a workflow step.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

MISSING = "scripts/overfit missing: land the pre-pass first (prepass.py, catalogs.py, verify.py, miniyaml.py)"

REQUIRED = ("prepass.py", "catalogs.py", "verify.py", "miniyaml.py", "rustscan.py")


def present() -> bool:
    return all((HERE / n).is_file() for n in REQUIRED)


def require() -> None:
    """Exit 2 with MISSING when the pre-pass tools are absent."""
    if not present():
        print(MISSING, file=sys.stderr)
        raise SystemExit(2)
