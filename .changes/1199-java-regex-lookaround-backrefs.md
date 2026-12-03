### Fixed

- Regular expressions in `=~` and `string.regexReplace` now accept the
  Java-dialect constructs they were rejecting: lookahead and lookbehind
  (`'a' =~ '(?=a)a'`, `'a' =~ 'a(?!b)'`), backreferences
  (`'aa' =~ '(a)\1'`), `\R` (any Unicode linebreak) and `\Q…\E`
  (literal quoting) — `\R` and the quote translated onto both engines,
  lookaround and backreference patterns compiled on a bounded
  backtracking engine whose budget refusal is a typed error
  (ADR-0763)
