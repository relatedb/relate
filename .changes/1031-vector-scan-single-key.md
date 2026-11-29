### Changed
- A FLOAT32 vector now counts 4 bytes per coordinate against a statement's workspace budget (it counted 8), and the vector `SEARCH` scan reads one property per candidate instead of rebuilding every candidate's full property map.
