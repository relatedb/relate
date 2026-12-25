//! The `vortex-store` build's loader parity seams on [`Database`]
//! (ADR-0734): how many shard parts the row-group store staged, and the
//! store's own batched row read, so the loader test can compare what the
//! store answers with the compact records' values. Doc-hidden like every
//! evaluation seam.

use relate_core::Result;
use relate_engine_api::GlobalCounts;
use relate_model::EntityKind;

use relate_executor::StoreRowRead;

use crate::Database;

impl Database {
    /// How many row-group parts the loader staged from the checkpoint's
    /// parquet-wide node shards; zero when the store was not opted in, no
    /// parquet-wide part loaded, or the store does not serve this open.
    /// Doc-hidden like the seam it asks.
    #[doc(hidden)]
    pub fn vortex_parts(&self) -> usize {
        self.inner.graph.vortex_parts()
    }

    /// The attached store's batched row read for `ids` and the named `keys`,
    /// as `(served, values)` per id — `None` when no store is attached, it
    /// does not serve the open's timestamp, or a key was never interned.
    /// Doc-hidden like the seam it asks.
    #[doc(hidden)]
    pub fn vortex_read_rows(
        &self,
        ids: &[i64],
        keys: &[&str],
    ) -> Result<Option<Vec<StoreRowRead>>> {
        let graph = &self.inner.graph;
        let mut kids = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(kid) = graph.interned_id(key) else {
                return Ok(None);
            };
            kids.push(kid);
        }
        graph.vortex_read_rows(graph.commit_ts(), ids, &kids)
    }

    /// The graph's exact ADR-0864 property counts of `kind` — the checkpoint
    /// column-choice input, so the replacement parity test can compare a
    /// store-on open's counts with the store-off oracle. Doc-hidden like the
    /// seam it asks.
    #[doc(hidden)]
    pub fn global_property_counts(&self, kind: EntityKind) -> GlobalCounts {
        self.inner.graph.property_counts(kind)
    }
}
