### Fixed

- A seconds fraction wider than nine digits — the nanosecond
  resolution's documented maximum — in a temporal string literal is now
  rejected with the reference engine's per-type text (`Text cannot be
  parsed to a LocalDateTime`, … to a DateTime, … to a Time, … to a
  LocalTime) instead of being silently truncated to the nanosecond tier;
  every spelling answers it — both datetime kinds in any zone form, both
  time kinds in colon and compact spellings, the decimal comma — and a
  tenth digit rejects even when it names no more value (the budget
  counts digits, not value), while nine-digit-or-fewer fractions keep
  parsing. The rejection answers the kind's own parse-fault class — the
  `SyntaxError` a literal reports at the query level, the class every
  other unparseable temporal text of that kind carries; the duration
  text's own fraction budget keeps its `ArgumentError` class.
