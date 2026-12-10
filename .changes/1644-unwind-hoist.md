### Fixed

- `WITH range(...) AS xs UNWIND xs AS i …` streams through the generator
  like the direct `UNWIND range(...)` form when every read of the
  variable is an `UNWIND` — the 50M-element shape that refused at the
  single-value cap now answers, and peak memory no longer follows N
  (REL8-3263). The list is still built (and the cap still applies) when
  the variable is read anywhere else, is volatile, reads a row variable,
  or is rebound.
