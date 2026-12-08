//! Per-bucket property-key statistics, kept while rows spill (ADR-0802).
//! The checkpoint writer picks a shard file's promoted columns from how
//! many of its rows carry each key and with what shape; the importer sees
//! every value once, as it spills the row, so it counts then and the
//! writer skips its first decode pass over the file.

use std::collections::BTreeMap;
use std::ops::Range;

use relate_core::Value;
use relate_engine_api::{counts_toward_stats, FlatShape, KeyStat, PromotedStats};
use rustc_hash::FxHashMap;

/// Ids per bucket. A statistics request is answered only for a range
/// whose ends fall on bucket boundaries (or past the last row), so the
/// bucket is the granularity a shard file's range must align to; it divides
/// the Parquet row-group cap's multiples a file's planned cuts land on.
pub(crate) const BUCKET: i64 = 1024;

/// One bucket's rows and, per interned key id, their [`KeyStat`].
#[derive(Default)]
pub(crate) struct Bucket {
    rows: u64,
    /// A value the fold cannot classify the way the writer does was seen.
    unclassified: bool,
    keys: FxHashMap<u32, KeyStat>,
}

impl Bucket {
    /// Count one more row.
    pub(crate) fn row(&mut self) {
        self.rows += 1;
    }

    /// Count `value` of key `key` under the writer's own counting rule.
    pub(crate) fn value(&mut self, key: u32, value: &Value) {
        // A vector is a column shape the writer's codec decides (its kind,
        // family and dimension), which this fold does not: the bucket cannot
        // vouch for the writer's walk, so a range holding one is unanswered.
        if matches!(value, Value::Vector { .. }) {
            self.unclassified = true;
            return;
        }
        if !counts_toward_stats(value) {
            return;
        }
        let seen = FlatShape::of_value(value);
        self.keys
            .entry(key)
            .and_modify(|stat| stat.add(seen))
            .or_insert_with(|| KeyStat::first(seen));
    }
}

/// The buckets of one entity table, by id order.
#[derive(Default)]
pub(crate) struct TableStats {
    buckets: Vec<Bucket>,
}

/// The bucket index of row `id`: the one spelling of the id-to-bucket map.
fn bucket_of(id: i64) -> usize {
    usize::try_from(id).expect("ids are non-negative") / usize::try_from(BUCKET).expect("positive")
}

impl TableStats {
    /// The bucket of row `id`, ids arriving in ascending order.
    pub(crate) fn bucket(&mut self, id: i64) -> &mut Bucket {
        let at = bucket_of(id);
        self.buckets
            .resize_with(self.buckets.len().max(at + 1), Bucket::default);
        &mut self.buckets[at]
    }

    /// The statistics of the `count` rows' ids in `ids`, key names from
    /// `names`; `None` when the range cuts a bucket.
    pub(crate) fn range(
        &self,
        ids: Range<i64>,
        count: i64,
        names: &[String],
    ) -> Option<PromotedStats> {
        // The range's end, clamped to the rows that exist: past the last row
        // there are no buckets. Both ends must fall on a bucket boundary,
        // or the clamped end on the last row.
        let end = ids.end.min(count).max(ids.start);
        let ends_on_boundary = end % BUCKET == 0 || end == count;
        if ids.start < 0 || ids.start % BUCKET != 0 || !ends_on_boundary {
            return None;
        }
        let (first, last) = (bucket_of(ids.start), bucket_of(end + BUCKET - 1));
        let mut rows = 0;
        let mut merged: FxHashMap<u32, KeyStat> = FxHashMap::default();
        for bucket in self.buckets.get(first..last)? {
            if bucket.unclassified {
                return None;
            }
            rows += bucket.rows;
            for (key, stat) in &bucket.keys {
                merged
                    .entry(*key)
                    .and_modify(|have| {
                        have.present += stat.present;
                        have.shape = have.shape.union(stat.shape);
                    })
                    .or_insert(*stat);
            }
        }
        let keys = merged
            .into_iter()
            .map(|(key, stat)| (names[key as usize].clone(), stat))
            .collect::<BTreeMap<_, _>>();
        Some(PromotedStats { rows, keys })
    }
}
