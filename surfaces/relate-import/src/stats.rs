//! Per-table property counts, kept while rows spill (ADR-0864). The
//! checkpoint writer picks a kind's promoted columns from how many of its
//! rows carry each key and with what shape; the importer sees every value
//! once, as it spills the row, so it counts then and the writer skips its
//! walk over every row. The counts are the global ones the engine keeps for
//! a live graph, by the same classifier.

use relate_core::Value;
use relate_engine_api::{GlobalCounts, KeyCounts, ValueShape};
use rustc_hash::FxHashMap;

/// One entity table's rows and, per interned key id, the shapes of the
/// values they carry.
#[derive(Default)]
pub(crate) struct TableCounts {
    rows: u64,
    keys: FxHashMap<u32, KeyCounts>,
}

impl TableCounts {
    /// Count one more row carrying `props`, whose interned key ids are
    /// `key_ids` (one per property, in order). A key named twice in one row
    /// reads back as its last value (the decode keeps the last), so only its
    /// last occurrence counts: the one home of last-value-wins for the
    /// counts (ADR-0864). Each value is classified by the shared classifier;
    /// a null is absent and counts nowhere.
    pub(crate) fn row(&mut self, key_ids: &[u32], props: &[(&str, Value)]) {
        assert_eq!(
            key_ids.len(),
            props.len(),
            "one interned key id per property"
        );
        self.rows += 1;
        for (at, (_, value)) in props.iter().enumerate() {
            if key_ids[at + 1..].contains(&key_ids[at]) {
                continue;
            }
            if let Some(shape) = ValueShape::of_value(value) {
                self.keys.entry(key_ids[at]).or_default().add(shape);
            }
        }
    }

    /// The table's counts, key names from `names` (indexed by key id).
    pub(crate) fn global(&self, names: &[String]) -> GlobalCounts {
        let mut counts = GlobalCounts {
            rows: self.rows,
            ..GlobalCounts::default()
        };
        for (key, key_counts) in &self.keys {
            counts
                .keys
                .entry(names[*key as usize].clone())
                .or_default()
                .merge(key_counts);
        }
        counts
    }
}
