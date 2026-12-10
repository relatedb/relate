### Changed

- The `@relate/relate-wasm` bundle is now built for speed (`wasm-opt -O2`):
  scans run about twice as fast, and the bundle is about 15 MB raw (3.3 MB
  brotli) instead of 9.5 MB (2.4 MB). `scripts/build-wasm.sh --mode size`
  builds the previous size-optimized bundle.
