### Changed

- A final `RETURN` with `SKIP`/`LIMIT` now streams over the HTTP Query API
  v2 as a window instead of being collected first, so large `LIMIT`ed
  answers hold less memory under concurrent load. Results are unchanged.
