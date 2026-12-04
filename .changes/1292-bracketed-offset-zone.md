### Fixed

- `datetime('2024-02-29T10:15[+02:00]')` and the other bracketed
  numeric-offset spellings (`[-05:00]`, `[+02]`, `[+0200]`, with or
  without a written offset beside the bracket) are rejected with the
  reference engine's `SyntaxError` instead of being read as the offset;
  `time('10:15[+02:00]')` answers the unparseable-text rejection, and a
  bracket not closed exactly once at the end of the text (`[UTC`,
  `[UTC]]`) is rejected as unparseable text. `[Z]`,
  `[UTC]`, IANA regions, written offsets and the map constructor's
  `timezone: '+02:00'` are unchanged.
