### Changed

- Single-seed `MorselPipeline` expansions now skip hop-0 label memoization in
  favour of batched label filtering and stream morsels directly into top-k
  (`ORDER BY … LIMIT`) windows without materializing rejected rows.
