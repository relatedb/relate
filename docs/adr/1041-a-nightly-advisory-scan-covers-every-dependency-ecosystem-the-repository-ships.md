---
type: adr
claim: 98ed78008c85990c643f8730289a2d93079d3714
area: infra
date: 2026-12-23
deciders: Relate maintainers
name: 1041-a-nightly-advisory-scan-covers-every-dependency-ecosystem-the-repository-ships
status: accepted
tags:
  - ci
  - supply-chain
  - security
title: A nightly advisory scan covers every dependency ecosystem the repository ships
REFERENCES:
  - "[[adr/0989-dependency-sources-are-an-allowlist]]"
  - "[[adr/0661-spec-harness-regression-gate]]"
---

# 1041: A nightly advisory scan covers every dependency ecosystem the repository ships

## Context

The repository ships code in several ecosystems and builds with container
images, and only one of them was watched for newly published advisories: the
root `Cargo.lock`, weekly. A new advisory can name a version a lock has
carried for months, and a pull request that does not touch the lock never
sees it, so the signal has to come from a schedule, not from a change.

Not scanned before this decision: the fuzz crate's own Cargo lock, npm
(`clients/javascript` and the Bolt websocket example), NuGet (three .NET
projects), Go, Maven (no lock file, so resolved from `pom.xml`), the optional
Python extras of `relate-python` (no lock file), and the container image the
repository ships. Dependabot likewise had no `nuget` or `docker` entry.

## Decision

1. **One nightly workflow, `dependency-advisories.yml`**, at 05:00 UTC and on
   dispatch. It replaces the weekly `cargo-deny.yml` schedule; the pull
   request gates in `cargo-deny.yml` (sources, advisories introduced by the
   change) are unchanged. It is a report, not a merge gate.
2. **One scanner per ecosystem family, each pinned by content**:
   `cargo-deny` over both Cargo locks (RustSec); `osv-scanner` over npm,
   NuGet, Go and Maven (Maven resolved transitively from the manifest), plus
   the Python extras resolved to exact versions at scan time; `pip-audit`
   over the same pinned extras as a second source for PyPI; Trivy over the
   product container image (item 7), failing on a fixable HIGH or CRITICAL
   finding.
   A release binary is pinned by its SHA-256, a Python tool by wheel hash, an
   image by digest. An unpinned scanner is a scanner an attacker can swap.
3. **Triage lives in each tool's own configuration**, every ignore carrying a
   reason and an expiry date after which it stops applying: `deny.toml`,
   `osv-scanner.toml`. `pip-audit` and Trivy have no ignore configuration and
   carry none: a Trivy finding is fixed in the image, never listed away. A fix is always preferred to an ignore.
4. **Inputs reach scanners through the environment**, never interpolated
   into a shell line, and the workflow holds no secret: the job token is
   read-only (`contents: read`), and only the report job widens it, to
   `issues: write`.
5. **A failing scanner step ends with why, how to fix and when to escalate**
   (`scripts/advisory_failure_block.sh`), the same block shape the other
   dependency gates print. A failing scheduled run opens one tracking issue,
   or comments on it while it stays open; a manual run never files.
6. **Trivy scans what ships, and nothing else.** The shipped container image
   is the one built from the repository-root `Dockerfile` (`FROM scratch`: the
   `relate` and `entrypoint` binaries plus the CA bundle). The job builds that
   image as the release does and scans the built image, so the binaries'
   contents are covered, strictly (a fixable HIGH or CRITICAL finding fails
   the run). Not scanned, because none of it is shipped: the baseline
   loadtest build and run images (`Dockerfile.baseline`), the Debian and Rust
   Debian images, the Jepsen control and database images, and the sonic image.
   They are left out of the scan, not placed on an ignore list. The `build`
   stage of the root `Dockerfile` is built but not shipped; it is scanned
   report-only, so its findings are visible and never fail the run.
7. **A scan that inspected nothing is a failure.** A `FROM scratch` image has
   no OS package database, so a strict Trivy run over it can exit 0 having
   looked at nothing. What the scan covers is therefore stated and checked:
   the Rust binaries' embedded dependency manifests (the build uses
   `cargo auditable`, ADR-0251), read by Trivy as the `bin/relate` and
   `bin/entrypoint` targets. `scripts/check_trivy_report.py` fails the job
   unless the report lists both. The CA bundle is a certificate file, not a
   package, and is covered by the CA-store check in the same job; the Rust
   crates of the binaries are also covered by `cargo-deny` on `Cargo.lock`.
   A canary step scans a pinned, known-vulnerable image with the same script
   and fails the job unless that scan goes red, so a scanner that stops
   finding things is itself a failure.
8. **Image findings are fixed in the image.** The `Dockerfile` pins its base
   images by digest. While upstream has not republished a tag that carries a
   fixed package, the `chef` and `certs` stages run `apk upgrade`; the
   upgrade goes once a republished digest is pinned. A base image is never
   given an ignore.
9. **Dependabot covers the same ecosystems**: `nuget`, `docker`, the fuzz
   crate's lock, the Bolt example and the pip-audit lock.

## Consequences

- A new advisory against an unchanged lock reaches the maintainers within a
  day instead of a week, for every ecosystem the repository ships.
- The first runs are red until the existing findings are fixed or ignored
  with an expiry. That red is the report working, not a flake, and it never
  blocks a merge.
- The Trivy job builds the product image, which costs a full in-container
  build each night (about 12 minutes on a developer machine; 20 minutes for the whole job in the
  first CI dispatch), in return for scanning exactly what ships.
- Four third-party scanners are a supply-chain surface of their own, which is
  why each is pinned by content and why the workflow holds no secret.
- A scheduled scan reads a database that changes between runs, so the same
  lock can pass one night and fail the next; the introduced-by-this-change
  pull request gate remains the deterministic one.

## Alternatives considered

- **Run the full scan on every pull request.** It re-checks unchanged locks
  and misses advisories published while no pull request is open.
- **Rely on Dependabot alerts alone.** They cover manifests it understands,
  not the container images or the Python extras, and they notify rather than
  fail a run with a recorded reason.
- **A hosted scanning service.** It needs a credential the repository does not
  hold, and the findings would live outside the repository's own triage files.
