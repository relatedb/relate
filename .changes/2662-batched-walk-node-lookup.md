### Changed

- Batch per-node table read guards and precompiled label-set bitmaps across general graph walk operators (`FrontierNfa`, `ShortestRoute`, and `MorselPipeline`) to reduce per-node lookup overhead.
