"""The canonical ADR-1050 expressions and the rule text, shared by the suites that pin them.

GitHub Actions cannot share an expression between workflow files, so the predicate is one
string repeated verbatim; test_ci_draft_predicate.py is what keeps the copies one.
"""

# "Draft for CI purposes": a draft, or a Dependabot PR a maintainer has not labelled.
DRAFT = ("(github.event.pull_request.draft || (github.event.pull_request.user.login == 'dependabot[bot]' "
         "&& !contains(github.event.pull_request.labels.*.name, 'full-ci')))")
# A `labeled` event that must start nothing: any label but `full-ci`, or `full-ci` on a PR that is not Dependabot's.
NOISE = ("(github.event.action == 'labeled' && (github.event.label.name != 'full-ci' "
         "|| github.event.pull_request.user.login != 'dependabot[bot]'))")

# Workflows that read the predicate: the automatic full-matrix lanes.
GATED = ["ci.yml", "spec-harness.yml", "load-perf.yml", "dotnet.yml"]
# Workflows that still read the raw field: three run only when a maintainer applies their own
# lane label (an explicit request); perf-det.yml is called only by ci.yml's `perf-det` job, which
# the predicate already gates through `full_ci` (ADR-1053).
RAW_OK = {"sqlite-gate.yml", "bench-dispatch.yml", "loadtest-pair.yml", "perf-det.yml"}

RULE = ("ADR-1050: a PR is a draft for CI purposes through one canonical expression, repeated verbatim "
        "(scripts/tests/test_ci_draft_predicate.py holds it). Fix: use that expression, never the raw "
        "`github.event.pull_request.draft`; escalate a change to the predicate itself.")
