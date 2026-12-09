### Fixed

- A bare `.` in `=~` and `string.regexReplace` no longer matches `\r`,
  NEL (U+0085), U+2028 or U+2029 outside dot-all mode, matching the
  Java regex dialect: `'a\rb' =~ 'a.b'` is now `false`. Inline `(?s)`
  and the scoped `(?s:…)` still let `.` match every character.
