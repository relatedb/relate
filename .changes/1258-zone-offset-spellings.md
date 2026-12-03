### Fixed

- `datetime('2024-02-29T10:15[GMT+2]')` and
  `datetime('2024-02-29T10:15[UTC+02:00]')` — a `GMT`/`UTC` zone prefix
  carrying an offset tail — are rejected with the reference engine's
  `SyntaxError` instead of being silently read as the offset `+02:00`;
  the bare prefix (`[UTC]`, `[GMT]`), IANA regions and written offsets
  are unchanged
