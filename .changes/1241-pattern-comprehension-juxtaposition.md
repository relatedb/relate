### Fixed

- A path pattern juxtaposed inside a pattern comprehension (`RETURN
  [p = (a)(b) | p]` — the pair at the body's head, in a longer run of
  bare nodes, anonymous, mid-body, or joined at a shared boundary
  variable, a `WHERE`-committed body alike) now fails at parse time with
  a positioned `JuxtaposedNodePatterns` syntax error at the `(` of the
  second element, matching the reference engine's `Invalid input '('`,
  instead of parsing and failing later in the lowered nested query with
  the unpositioned planner juxtaposition message; the legal
  comprehension bodies — a single path pattern, a parenthesized group,
  the `shortestPath()` wrapper, and juxtaposition beside a parenthesized
  quantified path pattern — are unchanged.
