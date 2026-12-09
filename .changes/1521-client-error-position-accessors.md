### Added

- The Go, Java, JavaScript, .NET and Swift clients expose where the engine
  located a statement error: `Position` (`Line`, `Column`, `Offset`) on the
  Go `*relate.Error`, `getPosition()` on the Java `RelateException`,
  `error.position` in JavaScript, `Position` on the .NET `RelateException`
  and `position` on the Swift `EngineError` — `nil`/`null` when the error has
  no source position.
