### Added

- `relate::store_info_uri` and `store_info`, with `StoreInfo`, `StoreLayout`, `StoreSnapshot` and `Manifest`, are re-exported from the `relate` crate: the cold read behind `relate info` (what a store holds, without opening it) no longer needs a direct `relate-storage` dependency pinned to the facade's version.
