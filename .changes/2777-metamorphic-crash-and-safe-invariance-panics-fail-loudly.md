### Notes

- The metamorphic nightly's rotating-seed lane splits its run from its triage: a crash of either with no report to triage now files the tracking issue and turns the job red, instead of ending green with nothing filed. Divergences still only file the issue.
- `make safe-invariance` (the full safe-mode invariance run) now exits 1 on an engine panic as well as on a difference, as its `engine panics` report line always counted them. `scripts/tests/test_workflow_alarms.py` evaluates the lane's conditions over a planted outcome table.
