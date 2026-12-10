### Fixed

- WASM package (`@relate/relate-wasm`): a JS string containing a lone
  surrogate — in `query`/`script`, or a hand-built `paramsJson` — now
  answers an `error` envelope naming the well-formedness rule, instead
  of silently crossing with the surrogate replaced by U+FFFD; a
  non-string argument is refused the same way, never a trap. Surrogate
  pairs (an emoji) cross untouched, and `JSON.stringify`'s escaped form
  keeps the engine's own `invalid params JSON` refusal.
