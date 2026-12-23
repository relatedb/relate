### Fixed

- An OPFS `write()` or `read()` that reports more bytes than it was offered (Chromium returned `2^32 - 8` after a partial write near quota) no longer panics the engine and ends the WASM instance: it is a typed storage error naming the reported and offered lengths, and the handle stays usable. A fractional or out-of-range reported length is refused rather than truncated.
