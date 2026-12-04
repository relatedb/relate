### Fixed

- A product that regroups around a negated number constant now answers
  the reference engine's value: `WITH 0.1 AS x RETURN x * -(0.2) * 0.3
  * 2` answers `-0.012` instead of `-0.012000000000000002` — a
  rewritten product chain is re-folded, so the negation joins the
  constant product (ADR-0782).
