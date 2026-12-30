//! The decoded caches' one shared budget and one-representation retention
//! (ADR-1065 point 9): the typed group columns, the block readers, the label
//! lists, the zone vectors and the group id lists draw from ONE byte limit
//! charged as one resident total, and a typed group decode retains only the
//! typed column — never its block reader beside it. Split from the parent test
//! module to keep that file under the shape gate's size.

use std::sync::Arc;

use relate_core::Value;

use super::super::column_source::{ColumnSource, GroupColumn};
use super::super::ctx::ReadCtx;
use super::super::row_group::RowGroupTable;
use super::{batch_with_labels, table};

/// One 8-row-group table carrying a long string `tag` and (optionally) its
/// label list — two decode caches' worth of bytes over the same groups.
fn tag_labels_table(rows: i64, labels: bool) -> RowGroupTable {
    let ids: Vec<i64> = (0..rows).collect();
    let tag: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| {
            Some(Value::String(Arc::from(
                format!("tag-{id:05}-value").as_str(),
            )))
        })
        .collect();
    if labels {
        let lists: Vec<Vec<&str>> = ids
            .iter()
            .map(|&id| vec![if id % 2 == 0 { "A" } else { "B" }])
            .collect();
        let batch = batch_with_labels(&ids, &lists, &[("tag", tag)]);
        RowGroupTable::from_arrow_batches(batch.schema().as_ref(), std::iter::once(Ok(batch)), 8)
            .unwrap()
    } else {
        table(&ids, &[("tag", tag)], 8)
    }
}

/// The decoded caches share ONE budget: two caches (the typed group columns
/// and the per-group label lists) filled past the limit together stay within
/// the one budget. The pre-change five-independent caches bounded each
/// separately, so the summed bytes passed the limit.
#[test]
fn the_shared_budget_bounds_the_decoded_caches() {
    let source = ColumnSource::new(vec![tag_labels_table(512, true)], 1 << 13, 1);
    let parts = source.snapshot();
    let kid = 0u32;
    for group in 0..(512 / 8) {
        // A typed group column and the group's label list, each over the one
        // budget when every group is read.
        assert!(source.column(0, kid, "tag", group).unwrap().is_some());
        assert!(source
            .column_in(&parts, 0, group, GroupColumn::Labels, &mut ReadCtx::new())
            .unwrap()
            .is_some());
    }
    let decoded = source.decoded_bytes();
    assert!(decoded > 0, "the caches retain decoded groups");
    assert!(
        decoded <= source.budget(),
        "the decoded caches summed {decoded} bytes over the one {} byte budget",
        source.budget(),
    );
}

/// A typed group decode retains ONE representation: it decodes the group's
/// block reader transiently and keeps only the typed column, so a later
/// scattered read of the same group misses the block-reader cache and decodes
/// it on demand. The pre-change typed decode also retained the block reader.
#[test]
fn a_typed_group_decode_retains_no_block_reader() {
    let ids: Vec<i64> = (0..8).collect();
    let key: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 3))).collect();
    let source = ColumnSource::new(vec![table(&ids, &[("key", key)], 8)], 1 << 20, 1);
    let kid = 0u32;
    assert!(source.column(0, kid, "key", 0).unwrap().is_some());
    let before = source.counters();
    assert!(source
        .chunk_values(&[0, 2, 4], kid, "key", &mut ReadCtx::new())
        .unwrap()
        .is_some());
    let after = source.counters();
    assert_eq!(
        after.leaf_hits - before.leaf_hits,
        0,
        "the typed decode retained no block reader for the group"
    );
    assert_eq!(
        after.leaf_misses - before.leaf_misses,
        1,
        "the scattered read decoded the block reader on demand"
    );
}

/// An evicted group re-decodes rather than serving a different group's bytes:
/// the cache key carries `(part, group, kid)`, so a reread after eviction
/// answers the same cells and is a fresh decode.
#[test]
fn an_evicted_group_rereads_identically() {
    let kid = 0u32;
    // One 8-row group's typed decode (and its zone) sizes the budget at just
    // over one group, so a second group evicts the first.
    let probe = ColumnSource::new(vec![tag_labels_table(16, false)], 1 << 30, 1);
    assert!(probe.column(0, kid, "tag", 0).unwrap().is_some());
    let budget = probe.decoded_bytes() + probe.decoded_bytes() / 2;
    let source = ColumnSource::new(vec![tag_labels_table(16, false)], budget, 1);
    let first: Vec<Value> = (0..8)
        .map(|row| {
            source
                .column(0, kid, "tag", 0)
                .unwrap()
                .unwrap()
                .value_at(row)
        })
        .collect();
    // Group 1's decode does not fit beside group 0, so it evicts group 0.
    assert!(source.column(0, kid, "tag", 1).unwrap().is_some());
    let before = source.test_counts().typed_buffers;
    let again: Vec<Value> = (0..8)
        .map(|row| {
            source
                .column(0, kid, "tag", 0)
                .unwrap()
                .unwrap()
                .value_at(row)
        })
        .collect();
    assert_eq!(again, first, "an evicted group rereads identically");
    assert_eq!(
        source.test_counts().typed_buffers - before,
        1,
        "the reread rebuilt the evicted group's typed column"
    );
    assert!(source.decoded_bytes() <= source.budget());
}
