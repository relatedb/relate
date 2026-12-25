### Notes

- Twenty-two of the safe-mode validator's 24 known-missed mutants leave the mutation lane's list: behaviour tests drive real statements through the safe-mode rules (no graph read means nothing to bound; a pattern comprehension in any clause that can carry one needs a `LIMIT`; a body ending in `WITH` is still bounded; the unique-key lookup exemption's exact conditions) (ADR-1014). Two stay listed: the `SKIP`/`LIMIT` terms of the graph-read fold, which the parser never lets carry a comprehension.
