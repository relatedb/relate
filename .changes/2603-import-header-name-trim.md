### Fixed

- `relate import` no longer keeps the whitespace around the colon in a header
  cell as part of the property name: `name : string` now names the property
  `name` (it created `"name "`), and `tags:string []` reads as the array
  `tags:string[]`.
