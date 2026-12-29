//! The carried-column key fold's store side (`GroupKeySource::Column`): the
//! store groups a batch's kept rows by one carried key column's own encoded
//! cells per row group and answers once per distinct cell — no per-row key
//! read, no per-row value. Split from the fold's landing path so that file
//! stays within the shape gate's size.

use std::collections::HashMap;
use std::sync::Arc;

use relate_core::{Result, Value};
use relate_ir::AggregateKind;

use super::super::column_source;
use super::super::ctx::ReadCtx;
use super::{FoldGroup, FoldOperand, FoldPrelude, GroupAcc, VortexStore};
use crate::exec::chunk::ColumnData;
use crate::graph::prop_store::{FoldRequest, GroupKeySource, PushedAgg};
use crate::graph::PropStore;

/// The largest distinct-key bucket table a column-keyed fold built since
/// the last take — the `test-hooks` seam proving the map is bounded by the
/// batch it folds, never the statement's key cardinality.
#[cfg(feature = "test-hooks")]
static KEYED_BUCKETS_MAX: relate_core::atomic64::AtomicU64 =
    relate_core::atomic64::AtomicU64::new(0);

/// The largest batch a column-keyed fold saw since the last take — the
/// denominator the bucket bound is proven against.
#[cfg(feature = "test-hooks")]
static KEYED_FOLD_IDS_MAX: relate_core::atomic64::AtomicU64 =
    relate_core::atomic64::AtomicU64::new(0);

/// Note one column-keyed fold's bucket count against its batch size, keeping
/// each maximum.
#[cfg(feature = "test-hooks")]
fn note_keyed_buckets(buckets: usize, ids: usize) {
    let buckets = buckets as u64;
    let _ = KEYED_BUCKETS_MAX.try_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |current| (buckets > current).then_some(buckets),
    );
    let ids = ids as u64;
    let _ = KEYED_FOLD_IDS_MAX.try_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |current| (ids > current).then_some(ids),
    );
}

/// Take the largest column-keyed bucket table since the last call,
/// resetting it — the `test-hooks` reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_keyed_buckets_max() -> u64 {
    KEYED_BUCKETS_MAX.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Take the largest batch a column-keyed fold saw since the last call,
/// resetting it — the `test-hooks` reader proving the bucket table's bound.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_keyed_fold_ids_max() -> u64 {
    KEYED_FOLD_IDS_MAX.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// One distinct key cell of a column-keyed fold, hashed without materializing
/// a property [`Value`]: the encoded cell's own kind projected into a
/// canonical-equivalence key (`-0.0 ≡ 0.0`; an integral float stays a float,
/// so the group's emitted key keeps its kind). A NaN never enters the map —
/// every NaN is its own class — and a heterogeneous fallback column declines
/// the fold before this type sees it.
#[derive(Clone, PartialEq, Eq, Hash)]
enum KeyCell {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(Arc<str>),
}

/// One kept row's cell bucketed by its [`KeyCell`], opening the bucket (and
/// its accumulator seats) on first sight. `value` is the cell's first-seen
/// [`Value`], which the bucket emits as the group's key.
fn key_bucket(
    index: &mut HashMap<KeyCell, u32>,
    groups: &mut Vec<Value>,
    results: &mut Vec<GroupAcc>,
    aggs: &[PushedAgg],
    cell: KeyCell,
    value: Value,
) -> Result<u32> {
    if let Some(&bucket) = index.get(&cell) {
        return Ok(bucket);
    }
    let bucket = new_key_bucket(groups, results, aggs, value)?;
    index.insert(cell, bucket);
    Ok(bucket)
}

/// One new bucket's seat: the group's key value, then one accumulator per
/// aggregate in the flat table.
fn new_key_bucket(
    groups: &mut Vec<Value>,
    results: &mut Vec<GroupAcc>,
    aggs: &[PushedAgg],
    value: Value,
) -> Result<u32> {
    let bucket = u32::try_from(groups.len())
        .map_err(|_| relate_core::Error::internal("a column-keyed fold exceeds u32 groups"))?;
    groups.push(value);
    results.extend(aggs.iter().map(GroupAcc::start));
    Ok(bucket)
}

impl VortexStore {
    /// One carried key column's per-group aggregate answers
    /// ([`super::PropStore::fold_keyed_column`]): each touched row group's
    /// kept rows are bucketed by their encoded key cell — the key never
    /// materializes per row — and each distinct cell answers with its
    /// aggregate partials. `Ok(None)` declines (not a column key, a delta
    /// row, an operand column the store does not carry, a fallback-kind
    /// key column); the caller runs its decoded fold.
    pub(in crate::graph::vortex_store) fn column_key_batch(
        &self,
        req: FoldRequest<'_>,
    ) -> Result<Option<crate::graph::prop_store::PushedKeyedAnswers>> {
        let FoldRequest {
            ts,
            ids,
            mask,
            pred,
            key,
            aggs,
            residual_keys,
        } = req;
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(None);
        }
        let GroupKeySource::Column(kid) = key else {
            return Ok(None);
        };
        let Some(name) = self.name(kid).filter(|_| self.carries(kid)) else {
            return Ok(None);
        };
        let Some(prelude) = self.fold_prelude(aggs, ids, residual_keys)? else {
            return Ok(None);
        };
        let FoldPrelude { operands, residual } = prelude;
        let active: Vec<usize> = (0..ids.len())
            .filter(|&index| {
                mask.get(index / 64)
                    .is_some_and(|word| word & (1u64 << (index % 64)) != 0)
            })
            .collect();
        if active.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let parts = self.source.snapshot();
        // The batch's one execution context: every kept group's predicate
        // answer and key-column decode shares it.
        let mut read = ReadCtx::new();
        let located = self.source.locate(&parts, ids, &mut read)?;
        if active.iter().any(|&index| located[index].is_none()) {
            return Ok(None);
        }
        let pred_keys = match pred {
            Some((pred, _)) => match self.pred_keys(pred) {
                Some(keys) => Some(keys),
                None => return Ok(None),
            },
            None => None,
        };
        // The batch's distinct cells in first-seen order, one per group of
        // the answer: the bucket map is bounded by the batch's ids, never
        // the statement's key cardinality.
        let mut dense: Vec<u32> = vec![0; ids.len()];
        let mut index: HashMap<KeyCell, u32> = HashMap::new();
        let mut groups: Vec<Value> = Vec::new();
        let mut results: Vec<GroupAcc> = Vec::new();
        for ((part, group), rows) in column_source::bucket_rows(&located, active.into_iter()) {
            let Some(kept) = self.kept_rows(
                &parts,
                part,
                group,
                &rows,
                pred,
                pred_keys.as_deref(),
                &mut read,
            )?
            else {
                return Ok(None);
            };
            if kept.is_empty() {
                continue;
            }
            let Some(column) =
                self.operand_column(&parts, part, group, kid.raw(), &name, &mut read)?
            else {
                return Ok(None);
            };
            let data = column.data();
            if matches!(data, ColumnData::Value(_)) {
                // A heterogeneous key column's equivalence is the canonical
                // tree's; the decoded fold answers it rather than a second
                // equivalence here.
                return Ok(None);
            }
            for &(batch, row) in &kept {
                let bucket = if column.is_null(row) {
                    key_bucket(
                        &mut index,
                        &mut groups,
                        &mut results,
                        aggs,
                        KeyCell::Null,
                        Value::Null,
                    )?
                } else {
                    match data {
                        ColumnData::Int(cells) => {
                            let value = cells[row];
                            key_bucket(
                                &mut index,
                                &mut groups,
                                &mut results,
                                aggs,
                                KeyCell::Int(value),
                                Value::Int(value),
                            )?
                        }
                        ColumnData::Bool(cells) => {
                            let value = cells[row];
                            key_bucket(
                                &mut index,
                                &mut groups,
                                &mut results,
                                aggs,
                                KeyCell::Bool(value),
                                Value::Bool(value),
                            )?
                        }
                        ColumnData::Utf8(cells) => {
                            let value = Arc::clone(&cells[row]);
                            key_bucket(
                                &mut index,
                                &mut groups,
                                &mut results,
                                aggs,
                                KeyCell::Str(Arc::clone(&value)),
                                Value::String(value),
                            )?
                        }
                        ColumnData::Float(cells) => {
                            let value = cells[row];
                            if value.is_nan() {
                                // Every NaN is its own equivalence class;
                                // the first-seen cell is the group's key.
                                new_key_bucket(
                                    &mut groups,
                                    &mut results,
                                    aggs,
                                    Value::Float(value),
                                )?
                            } else {
                                // `0.0 ≡ -0.0`; the first-seen cell stays
                                // the group's emitted key.
                                let bits = if value == 0.0 {
                                    0.0f64.to_bits()
                                } else {
                                    value.to_bits()
                                };
                                key_bucket(
                                    &mut index,
                                    &mut groups,
                                    &mut results,
                                    aggs,
                                    KeyCell::Float(bits),
                                    Value::Float(value),
                                )?
                            }
                        }
                        ColumnData::Value(_) => unreachable!("the fallback kind declined above"),
                    }
                };
                dense[batch] = bucket;
            }
            let group_rows = self.source.group_rows(&parts, part, group)?;
            let whole_group = kept.len() == group_rows
                && kept
                    .iter()
                    .all(|&(index, _)| dense[index] == dense[kept[0].0]);
            let key_counts: Option<Vec<i64>> =
                match operands.iter().find_map(|operand| match operand {
                    FoldOperand::KeyCount(columns) => Some(columns),
                    _ => None,
                }) {
                    Some(columns) => {
                        match self.key_count_rows(
                            &parts, part, group, &kept, columns, residual, &mut read,
                        )? {
                            Some(counts) => Some(counts),
                            None => return Ok(None),
                        }
                    }
                    None => None,
                };
            for (agg_index, agg) in aggs.iter().enumerate() {
                let fold = FoldGroup {
                    parts: &parts,
                    dense: &dense,
                    agg_count: aggs.len(),
                    results: &mut results,
                    part,
                    group,
                    kept: &kept,
                    whole_group,
                    agg,
                    operand: &operands[agg_index],
                    key_counts: key_counts.as_deref(),
                    agg_index,
                };
                if !self.fold_group(fold, &mut read)? {
                    return Ok(None);
                }
            }
        }
        debug_assert!(
            groups.len() <= ids.len(),
            "a column-keyed fold's buckets are bounded by its batch"
        );
        #[cfg(feature = "test-hooks")]
        note_keyed_buckets(groups.len(), ids.len());
        let mut answers: crate::graph::prop_store::PushedKeyedAnswers =
            Vec::with_capacity(groups.len());
        for (value, accs) in groups.into_iter().zip(results.chunks(aggs.len())) {
            let mut folds: Vec<Option<crate::graph::PushedFold>> = Vec::with_capacity(aggs.len());
            for (acc, agg) in accs.iter().zip(aggs) {
                folds.push(match acc {
                    GroupAcc::Count(count) => Some(crate::graph::PushedFold::Count(*count)),
                    GroupAcc::Sum { sum, n } => {
                        if *n == 0 {
                            None
                        } else {
                            let sum = i64::try_from(*sum).map_err(|_| {
                                relate_core::Error::internal(
                                    "a pushed integer sum left the i64 range",
                                )
                            })?;
                            Some(crate::graph::PushedFold::ExactSum { sum, n: *n })
                        }
                    }
                    GroupAcc::Extreme(Some(value)) => Some(crate::graph::PushedFold::Extreme {
                        min: agg.kind == AggregateKind::Min,
                        value: value.clone(),
                    }),
                    GroupAcc::Extreme(None) => None,
                });
            }
            answers.push((value, folds));
        }
        Ok(Some(answers))
    }
}
