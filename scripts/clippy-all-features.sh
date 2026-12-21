#!/usr/bin/env bash
# Workspace clippy with every non-Vortex feature on (ADR-0963). A script, not
# a stage command line, because the feature list is a command substitution
# and the stage runner does no shell expansion. Run as `bash` from the
# workspace root.
set -euo pipefail

features="$(python3 scripts/non_vortex_features.py)"
exec cargo clippy --workspace --all-targets --exclude relate-python \
    --features "$features" -- -D warnings
