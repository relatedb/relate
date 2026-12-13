### Added

- `db.stats.retrieve('GRAPH COUNTS')` now serves the live entity counts the engine already maintains: `data.nodes` and `data.relationships` join the payload (one bare `{count}` total entry, then one entry per label / relationship type carrying live entities, name-ordered). Node counts by label and relationship counts by type are one call now, instead of one count query per label/type.
