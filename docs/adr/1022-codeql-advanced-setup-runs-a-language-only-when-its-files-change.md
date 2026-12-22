---
type: adr
area: infra
claim: 6ee24f23d43d31844a4cf3201caf2069ae6edc16
date: 2026-12-22
deciders: Relate maintainers
name: 1022-codeql-advanced-setup-runs-a-language-only-when-its-files-change
status: accepted
tags:
  - ci
  - security
  - code-scanning
title: CodeQL runs in advanced setup, and a pull request analyses a language only when its files change
REFERENCES:
  - "[[adr/0976-one-aggregate-ci-gate-check]]"
---

# ADR-1022: CodeQL runs in advanced setup, and a pull request analyses a language only when its files change

## Context

Code scanning runs from GitHub's default setup, a repository setting that
analyses eight languages (rust, python, actions, c-cpp, csharp, go,
java-kotlin, javascript-typescript) on every pull request, on every push
to main and weekly. It has no workflow file, so it has no path filters: a
pull request that edits one shell script or one workflow still starts all
eight analyses.

The cost is the Rust analysis. Over recent runs `Analyze (rust)` takes
about 18 minutes (p50 17.9, maximum 21.1, nine runs) while each of the
other seven takes one to two (p50 0.9 to 1.7). A bash-only or
workflow-only pull request waits those 18 minutes for an analysis of code
it did not touch. The yield is lopsided too: of 167 alerts the Rust
analysis has raised, none led to a code fix, while the actions and python
analyses carry all the fixes. No ruleset requires a CodeQL check, so the
wait is not a merge gate; it is runner time and a slow, noisy checks list.

Applied to the last 40 merged pull requests, the filters below would have
run the Rust analysis on 20 of them (the other 20 changed no Rust, Cargo
or toolchain file), actions on 10, python on 8, javascript-typescript on
1, and the remaining languages on none. Main would keep running all eight.

## Decision

CodeQL moves from default to advanced setup, as one workflow,
`.github/workflows/codeql.yml`:

- **One path table.** `scripts/codeql_changes.py` names, per language, the
  files that can change its analysis (rust: `*.rs`, `Cargo.toml`,
  `Cargo.lock`, `rust-toolchain*`, `.cargo/`; python: `*.py`,
  `pyproject.toml`; actions: `.github/workflows/`, `.github/actions/`;
  c-cpp, csharp, go, java-kotlin and javascript-typescript by their
  source suffixes, project files and, for csharp, `clients/dotnet/`). It
  is the only place a language's files are named.
- **One `changes` job and one analysis job per language.** The `changes`
  job reads the pull request's diff the way `ci.yml`'s `changes` job does
  (a failed diff read fails the job, never reads as "no files") and
  prints one output per language from the table. Each `analyze-<language>`
  job runs `if: needs.changes.outputs.<language> == 'true'`, so a language
  a pull request does not touch shows as skipped, not missing. Actions
  are pinned to commit SHAs, every job has `timeout-minutes`, and only the
  analysis jobs hold `security-events: write`.
- **Main keeps full coverage.** A push to main, the weekly schedule and a
  manual dispatch analyse every language. A pull request that changes
  `codeql.yml` or the table analyses every language, so a wrong table
  cannot hide the effect of its own edit.
- **A test pins the two together.** `scripts/tests/test_codeql_changes.py`
  fails when a language is in the table without its job (or the reverse),
  when an analysis job has no path condition, when an action is not
  pinned, or when `security-events: write` appears outside an analysis
  job. Its message names the fix: add the missing job or table entry;
  never add an analysis job that runs unconditionally.

Advanced and default setup cannot both be on: the repository setting
"Default setup" under Settings, Code security must be turned off when this
lands. That is a repository setting, not a file, and is not changed by the
pull request.

## Consequences

- A pull request waits only for the languages it touches; the Rust
  analysis stops running on the half of pull requests that change no Rust.
- Skipped analysis jobs report as skipped. Nothing requires the check
  names, so no ruleset needs an update; the names stay `Analyze
  (<language>)`.
- Coverage on main is unchanged (all languages on every push and weekly).
  A vulnerability introduced by a change to a file outside a language's
  filter is not found on that pull request; it is found on the push to
  main. The filters name every file the language's extractor reads, so
  the gap is a build-time dependency the table does not list; adding a
  language or a project file kind means adding it to the table.
- Query-suite and threat-model choices of the default setup (default
  suite, remote threat model) stay the action's defaults here; changing
  them is a one-line edit to the workflow.

## Alternatives considered

- **Keep default setup.** No file to maintain, but every pull request pays
  the 18-minute Rust analysis and the setup offers no path filters.
- **Run Rust on main and weekly only.** Cheapest, but a pull request that
  changes Rust gets no CodeQL signal before merge; the path filter keeps
  that signal exactly where it can matter.
- **A path-filtered `on.pull_request.paths` per workflow.** One workflow
  can have only one `paths` list, so per-language filters would mean eight
  workflows with eight copies of the setup.

## Later references

None.
