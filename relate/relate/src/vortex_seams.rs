//! The `vortex-store` build's test and store-info seams on [`Database`]
//! (ADR-0734): the loader's column-batch import and the attached column
//! source's typed read. One gated module, so the public facade's own file
//! carries no per-method feature gate.

use relate_core::{Result, Value};

use crate::Database;

impl Database {
    /// How many row-group parts the loader attached (ADR-0734 point 2) —
    /// the tests' seam for the column-batch import; zero when the store
    /// was not opted in or no parquet-wide node part loaded. Doc-hidden
    /// like the seam it asks.
    #[doc(hidden)]
    pub fn column_source_parts(&self) -> usize {
        self.inner.graph.column_source_parts()
    }

    /// One restored row's compact-record property key names, without the
    /// attached column source's promoted keys merged in — the store-on
    /// loader tests' proof that a parquet-wide part's promoted keys were
    /// left to the source (ADR-0734 point 8). `None` when no row is visible.
    /// Doc-hidden like the seam it asks.
    #[doc(hidden)]
    pub fn compact_prop_keys(&self, id: i64) -> Option<Vec<String>> {
        self.inner
            .graph
            .compact_prop_keys(id, self.inner.graph.commit_ts())
    }

    /// One attached part's decoded group column (`Value::Null` for an
    /// absent cell), or `None` when no source is attached or the part does
    /// not carry the key — the loader tests' read of the sealed table.
    #[doc(hidden)]
    pub fn column_source_group_values(
        &self,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Vec<Value>>> {
        self.inner
            .graph
            .column_source_group_values(part, key, group)
    }

    /// The column source's delta entry count — the changed rows a
    /// checkpoint's seal folds into the base (ADR-0734 point 6). Zero when
    /// the store was not opted in or every delta row is sealed.
    #[doc(hidden)]
    pub fn column_source_delta_rows(&self) -> usize {
        self.inner.graph.column_source_delta_rows()
    }
}
