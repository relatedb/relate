#!/usr/bin/env python3
"""check_cache_save_main_only.py: each cache-step shape that saves from a pull
request is refused, each main-only shape passes."""
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import check_cache_save_main_only as guard  # noqa: E402

MAIN = "${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) }}"
PR_ON = "on:\n  pull_request:\n"
PUSH_ON = "on:\n  schedule:\n    - cron: '0 3 * * *'\n"


def findings(text, on=PR_ON):
    with tempfile.TemporaryDirectory() as root:
        os.makedirs(os.path.join(root, ".github/workflows"))
        with open(os.path.join(root, ".github/workflows/w.yml"), "w") as f:
            f.write(on + "jobs:\n  j:\n    steps:\n" + text)
        return guard.findings(root)


class CacheSaveMainOnly(unittest.TestCase):
    def test_rust_cache_without_save_if_is_refused(self):
        out = findings("      - uses: Swatinem/rust-cache@abc # v2\n      - run: x\n")
        self.assertEqual(len(out), 1, out)

    def test_rust_cache_with_an_unrelated_save_if_is_refused(self):
        out = findings("      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: ${{ steps.a.outputs.cache-hit != 'true' }}\n")
        self.assertEqual(len(out), 1, out)

    def test_rust_cache_with_a_default_branch_save_if_passes(self):
        text = f"      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: {MAIN}\n          shared-key: k\n      - run: x\n"
        self.assertEqual(findings(text), [])

    def test_save_without_a_default_branch_condition_is_refused(self):
        out = findings("      - uses: actions/cache/save@abc # v6\n        with:\n          path: p\n          key: k\n")
        self.assertEqual(len(out), 1, out)

    def test_save_with_a_default_branch_condition_passes(self):
        text = f"      - if: github.ref == format('refs/heads/{{0}}', github.event.repository.default_branch)\n        uses: actions/cache/save@abc # v6\n        with:\n          path: p\n          key: k\n"
        self.assertEqual(findings(text), [])

    def test_combined_cache_in_a_pull_request_workflow_is_refused(self):
        out = findings("      - uses: actions/cache@abc # v6\n        with:\n          path: p\n          key: k\n")
        self.assertEqual(len(out), 1, out)

    def test_combined_cache_outside_a_pull_request_workflow_passes(self):
        text = "      - uses: actions/cache@abc # v6\n        with:\n          path: p\n          key: k\n"
        self.assertEqual(findings(text, on=PUSH_ON), [])

    def test_restore_alone_passes(self):
        text = "      - uses: actions/cache/restore@abc # v6\n        with:\n          path: p\n          key: k\n"
        self.assertEqual(findings(text), [])

    def rust_cache(self, save_if):
        return f"      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: {save_if}\n"

    def test_an_inverted_save_if_is_refused(self):
        out = findings(self.rust_cache("${{ github.ref != 'refs/heads/main' }}"))
        self.assertEqual(len(out), 1, out)

    def test_a_negated_save_if_is_refused(self):
        out = findings(self.rust_cache("${{ !(github.ref == 'refs/heads/main') }}"))
        self.assertEqual(len(out), 1, out)

    def test_a_save_if_that_only_mentions_the_branch_in_a_comment_is_refused(self):
        out = findings(self.rust_cache("true # refs/heads/main"))
        self.assertEqual(len(out), 1, out)

    def test_a_save_if_widened_by_or_is_refused(self):
        out = findings(self.rust_cache("${{ github.ref == 'refs/heads/main' || github.event_name == 'pull_request' }}"))
        self.assertEqual(len(out), 1, out)

    def test_a_save_if_whose_literal_is_not_the_default_branch_is_refused(self):
        out = findings(self.rust_cache("${{ github.ref == 'refs/heads/dev' }}"))
        self.assertEqual(len(out), 1, out)

    def test_a_save_if_that_is_a_bare_string_naming_the_branch_is_refused(self):
        out = findings(self.rust_cache("'refs/heads/main'"))
        self.assertEqual(len(out), 1, out)

    def test_an_if_with_an_inverted_default_branch_check_is_refused(self):
        text = "      - if: github.ref != 'refs/heads/main'\n        uses: actions/cache/save@abc # v6\n        with:\n          path: p\n          key: k\n"
        out = findings(text)
        self.assertEqual(len(out), 1, out)

    def test_a_plain_multi_line_save_if_continuation_is_read(self):
        widened = "      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: github.ref == 'refs/heads/main'\n            || github.event_name == 'pull_request'\n          shared-key: k\n"
        self.assertEqual(len(findings(widened)), 1)
        narrowed = "      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: github.ref == 'refs/heads/main'\n            && inputs.save != 'false'\n          shared-key: k\n"
        self.assertEqual(findings(narrowed), [])

    def test_a_literal_main_ref_conjunction_passes(self):
        self.assertEqual(findings(self.rust_cache("${{ inputs.save != 'false' && github.ref == 'refs/heads/main' }}")), [])

    def test_a_reversed_operand_comparison_passes(self):
        self.assertEqual(findings(self.rust_cache("${{ 'refs/heads/main' == github.ref }}")), [])

    def test_a_block_scalar_save_if_is_read_as_its_expression(self):
        text = "      - uses: Swatinem/rust-cache@abc # v2\n        with:\n          save-if: >-\n            ${{ github.ref == 'refs/heads/main' }}\n          shared-key: k\n"
        self.assertEqual(findings(text), [])

    def test_a_trailing_comment_after_a_main_only_save_if_passes(self):
        self.assertEqual(findings(self.rust_cache(MAIN + " # main only")), [])

    def test_the_repository_is_clean(self):
        root = os.path.join(os.path.dirname(__file__), "..", "..")
        self.assertEqual(guard.findings(os.path.abspath(root)), [])


if __name__ == "__main__":
    unittest.main()
