# Script-test targets that run one suite family each (included from the
# Makefile at the place they used to sit; the Makefile is at the 1000-line
# split bound). Annotated and phony like every target (the Makefile's
# ANNOTATED reads mk/*.mk beside it); each is a member of test-scripts, listed
# on the Makefile's test-scripts line.

## test-pr-classify: Unit-test the PR classifier — the pure policy, the
##   diff cut, the state-document layer, the large-PR transport, and the pinned contract, one
##   test module per source module (scripts/pr_classify*.py)
test-pr-classify:
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_classify.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_classify_diff.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_classify_state.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_classify_contract.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_classify_io.py

## test-pr-review-map: Unit-test the PR architecture review map — workspace
##   graph parsing, auto-zoom module edges, Mermaid rendering, and sticky
##   comment upsert (scripts/pr_review_map*.py)
test-pr-review-map:
	$(PYTHON) $(CURDIR)/scripts/tests/test_pr_review_map.py

## test-install-sh: Offline stub-curl harness for distribution/install.sh
test-install-sh:
	sh $(CURDIR)/scripts/tests/test_install_sh.sh

## test-release-dryrun: The release dry-run lane's unit suites (ADR-0967, ADR-0970) —
##   install.sh against a locally served, signed throwaway release over
##   real HTTPS, with the one-line patched-key copy guard and the tamper,
##   wrong-key and wrong-version refusals (needs openssl and ssh-keygen);
##   the sdist and npm package checks' canaries
test-release-dryrun:
	$(PYTHON) $(CURDIR)/scripts/tests/test_release_dryrun_installer.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_release_dryrun_packages.py

## test-release-dryrun-seeded: Seeded-failure proof for the heavy dry-run's
##   archive-build and sdist-venv legs (ADR-0968, ADR-0971) — check-package.sh
##   --verify fails on a crate whose archive lacks a file it reads and the
##   default mode fails on an unversioned path dependency; the sdist install
##   leg goes red on wrong rows, a missing build input, an unimportable
##   package and zero or two sdists (needs cargo and a venv with pip; skips
##   loudly without them unless RELATE_REQUIRE_TOOLS=1)
test-release-dryrun-seeded:
	sh $(CURDIR)/scripts/tests/test_check_package_verify.sh
	$(PYTHON) $(CURDIR)/scripts/tests/test_release_dryrun_sdist_install.py

## test-sign-repo-metadata: The repository signing key suite — the
##   committed public key and fingerprint verify the committed fixture
##   signature, and sign-repo-metadata.sh signs, self-verifies and fails
##   closed on an empty or wrong secret key (skips without gpg)
test-sign-repo-metadata:
	sh $(CURDIR)/scripts/tests/test_sign_repo_metadata.sh

## test-build-apt-repo: The Debian/Ubuntu channel builder suite
##   (scripts/build-apt-repo.sh: the .deb control declares the glibc floor
##   and carries the provenance marker, the Packages/Release indices carry
##   the right digests, and Release is signed with the repository key the
##   tree publishes; skips without dpkg-deb or gpg)
test-build-apt-repo:
	sh $(CURDIR)/scripts/tests/test_build_apt_repo.sh

## test-android-aar: The Android AAR publisher suite (scripts/android-aar.sh):
##   publish resolves a relative --out from any working directory before
##   signing and zipping the Central Portal bundle under the group path
##   (the v1.6.0 Central publish died on the opposite)
test-android-aar:
	sh $(CURDIR)/scripts/tests/test_android_aar.sh

## test-common-sh: The scripts/lib/common.sh helper suite — sha256_of's
##   bare-hex contract holds whatever the file's name looks like (the
##   release runners' Windows legs hash $RUNNER_TEMP paths)
test-common-sh:
	sh $(CURDIR)/scripts/tests/test_common_sh.sh

## test-stage-timing: scripts/stage-timing.sh — the label/seconds record, the
##   wrapped command's exit status and arguments, the usage refusal
test-stage-timing:
	sh $(CURDIR)/scripts/tests/test_stage_timing.sh

## test-ca-patch-copies: The eMudhra CA workaround's post-condition — every copy
##   (the composite action and the inline pre-checkout steps) is one text,
##   matches certificate subjects not file names, and fails closed on a store
##   holding an eMudhra certificate (needs openssl)
test-ca-patch-copies:
	$(PYTHON) $(CURDIR)/scripts/tests/test_ca_patch_copies.py

## test-overfit-lane: The overfit audit lane's scripts and workflow (shard map
##   covers the tree, selector and plan, findings check, issue renderer, the
##   workflow's trust boundaries); needs the pre-pass tools for the tree checks
test-overfit-lane:
	$(PYTHON) $(CURDIR)/scripts/tests/test_overfit_lane.py

## test-zizmor-ratchet: scripts/zizmor_ratchet.py — a new finding fails, a
##   resolved one does not, lines do not matter, the committed baseline is sorted
test-zizmor-ratchet:
	$(PYTHON) $(CURDIR)/scripts/tests/test_zizmor_ratchet.py

## test-cache-save-guard: scripts/check_cache_save_main_only.py — every cache
##   step that can save from a pull request is refused, the main-only shapes pass,
##   and the repository itself is clean
test-cache-save-guard:
	$(PYTHON) $(CURDIR)/scripts/tests/test_check_cache_save_main_only.py

## test-loadtest-pair-inputs: the loadtest-pair dispatch takes a PR or two full SHAs, never both
test-loadtest-pair-inputs:
	$(PYTHON) $(CURDIR)/scripts/tests/test_loadtest_pair_inputs.py

## test-cadence-alert: scripts/cadence_red_streak.py (three reds file one issue,
##   the hourly main run files on its first, a green closes it) and
##   scripts/ci_hourly_noop.py (an hourly run with nothing new skips); the cadence gate-step test needs PyYAML and runs in
##   the review-scripts workflow beside test_ci_gate.py
test-cadence-alert:
	$(PYTHON) $(CURDIR)/scripts/tests/test_cadence_red_streak.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_check_deny_expiry.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_ci_hourly_noop.py

## test-remediation: every gate script that can fail a PR ends its failure
##   with the remediation block (why it is a rule, how to fix, escalation)
test-remediation:
	$(PYTHON) $(CURDIR)/scripts/tests/test_remediation.py

## test-advisories-new: scripts/advisories_new.py — only an advisory on an added
##   or version-changed package counts; an unreadable scan never passes (+ check_trivy_report.py)
test-advisories-new:
	$(PYTHON) $(CURDIR)/scripts/tests/test_advisories_new.py && $(PYTHON) $(CURDIR)/scripts/tests/test_trivy_report.py

## test-cargo-deny-sources: Seeded-failure proof for the dependency-sources gate
##   (ADR-0989) — `cargo deny check sources` under deny.toml fails on a git
##   dependency and passes a path-only control; hermetic (a file:// git
##   fixture; skips loudly without cargo-deny unless RELATE_REQUIRE_TOOLS=1)
test-cargo-deny-sources:
	sh $(CURDIR)/scripts/tests/test_cargo_deny_sources.sh

## test-workspace-lints-seeded: Seeded-failure proof for the workspace lint
##   policy (ADR-0963) — a todo!() and a stale #[expect] in a scratch crate
##   under the root manifest's lint tables read red, a clean control green;
##   skips loudly without clippy unless RELATE_REQUIRE_TOOLS=1 (the Lint job)
test-workspace-lints-seeded:
	sh $(CURDIR)/scripts/tests/test_workspace_lints_seeded.sh

## test-remediation-ci: the lint and dependency gates configured in CI end a
##   failure with why / how to fix / escalation
test-remediation-ci:
	$(PYTHON) $(CURDIR)/scripts/tests/test_remediation_ci.py

## test-process-metrics: scripts/process_metrics.py on recorded and built replies
##   (no network): superseded is never red, main coverage and commits covered per
##   failing verdict, per-PR stage clamping, an unreadable endpoint fails the run
test-process-metrics:
	$(PYTHON) $(CURDIR)/scripts/tests/test_process_metrics.py

## test-gitleaks-scan: scripts/gitleaks-scan.sh on a throwaway repository — a
##   committed token fails redacted, a clean or empty range passes (skips
##   loudly without gitleaks; GITLEAKS_REQUIRED=1 fails instead, as the
##   gitleaks workflow sets it)
test-gitleaks-scan:
	bash $(CURDIR)/scripts/tests/test_gitleaks_scan.sh
