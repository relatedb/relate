### Notes

- New `pr-classify` CI lane labels every pull request (drafts included)
  `complexity:*`, `risk:*`, and `changelog:*` from one Fireworks Rune
  decision-model pass over its description, ADRs, and diff; policy lives
  in `scripts/pr_classify.py` and AGENTS.md sends a merging agent to the
  `changelog:` label before the flip
