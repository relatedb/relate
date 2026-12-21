### Notes

- Safe mode is now pinned statement by statement (ADR-0477, ADR-0849): a
  checked-in matrix of refusals, admissions and the known whole-store-write
  bypasses, and a difference check proving every statement safe mode admits
  answers as it does with safe mode off. `make safe-invariance` runs the
  check over whole Gherkin corpora on demand. Test-only; no behaviour change.
