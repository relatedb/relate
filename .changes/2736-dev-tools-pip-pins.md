### Notes

- The dev-tools table (ADR-1052) now pins Python packages: `maturin`, `pytest`, `behave` and the three `neo4j` driver pins carry a `method = "pip"` entry, and the CI python job, both spec-harness venvs, the release docker smoke and `scripts/bolt-smoke.sh` read them through `scripts/dev_tools.py`. A `pip install` that reads no version from the table fails `test_dev_tools.py` unless it is in the shrink-only `UNDECLARED_PIP` list (the lanes not yet pinned).
