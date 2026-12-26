### Fixed

- A large JSON parameter (`params_from_json`, and `paramsJson` on every surface) decodes in one pass instead of three intermediate trees: a 5M-integer list peaks at 213 MB instead of 1213 MB. On wasm a 5M-integer parameter now runs, and a 10M-integer one is refused with `resource limit exceeded: wasm-default-memory-limit` where it used to trap the instance.
