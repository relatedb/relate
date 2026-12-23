#!/usr/bin/env bash
# Scan one container image with Trivy and write the JSON report (ADR-1041).
#
# Usage: trivy_scan.sh [--report-only] IMAGE REPORT.json
#
# IMAGE is a name in the local Docker daemon or a registry reference. The scan
# is strict: a fixable HIGH or CRITICAL finding exits 1 (after the report is
# written, so a failing run still leaves the evidence). --report-only keeps the
# findings and exits 0. Trivy runs from its release image, pinned by digest
# (the multi-arch index digest of 0.77.0; the content address is the checksum).
# The release tarball is not used: the Actions token is refused by the
# aquasecurity release API, so scripts/github-download.sh cannot fetch it.
# Bump: pull the new tag's index digest from ghcr.io and replace both below.
set -euo pipefail

TRIVY_IMAGE="ghcr.io/aquasecurity/trivy:0.77.0@sha256:6c905f47039ccead7e05e9c452b9a880e02d5a410d7eb6b70fa71fd9f7f54a36"

exit_code=1
if [ "${1:-}" = "--report-only" ]; then
  exit_code=0
  shift
fi
[ "$#" -eq 2 ] || { echo "usage: trivy_scan.sh [--report-only] IMAGE REPORT.json" >&2; exit 2; }
image="$1"
report="$2"

outdir="$(mktemp -d)"
trap 'rm -rf "$outdir"' EXIT
chmod 0777 "$outdir"

rc=0
docker run --rm \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$outdir:/out" \
  "$TRIVY_IMAGE" image --quiet --no-progress --scanners vuln \
  --severity HIGH,CRITICAL --ignore-unfixed \
  --format json --output /out/report.json --exit-code "$exit_code" "$image" || rc=$?

# A scan that wrote no report is a failure of the scan, never a pass.
[ -s "$outdir/report.json" ] || { echo "trivy_scan: no report written for $image (trivy exit $rc)" >&2; exit 1; }
cp "$outdir/report.json" "$report"
exit "$rc"
