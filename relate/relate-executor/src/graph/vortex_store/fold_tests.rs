//! The store's pushed aggregate fold (ADR-1065): every aggregate kind per
//! executor-supplied group, the statistics-only answer for a whole row
//! group (no decode, no `Value`), the decoded answer for a partial group,
//! the per-row key-count operand (`size(keys(n))`: the carried columns'
//! validity plus the caller's residual counts), the values grouping mode,
//! and the declines that leave the caller's decoded fold to answer. A child
//! of [`super`], beside [`super::filter_tests`], which owns the sibling
//! `count(*)` fold tests through the seam.

use indexmap::IndexMap;

use relate_core::Value;
use relate_ir::AggregateKind;

use super::tests::{carried_kid, staged_store, table};
use crate::exec::AggAccum;
use crate::graph::{FoldRequest, GroupKeySource, PropStore, PushedAgg, PushedOperand};

/// The five aggregates one test fold computes per group: count(*),
/// count(v), sum(v), min(v), max(v).
fn five_aggs(store: &super::VortexStore) -> Vec<PushedAgg> {
    let v_kid = carried_kid(store, "v");
    vec![
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::RowCount,
        },
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Sum,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Max,
            operand: PushedOperand::Column(v_kid),
        },
    ]
}

/// One grouped sink over the distinct `g` values `0..groups`, with one
/// accumulator seat per aggregate.
fn grouped_sink(groups: i64, aggs: &[PushedAgg]) -> crate::exec::TableStorage {
    let mut map = IndexMap::new();
    for g in 0..groups {
        let accs = aggs.iter().map(seat).collect::<Vec<_>>();
        map.insert(
            vec![crate::group_key::GroupKey::new(&Value::Int(g))],
            (vec![Value::Int(g)], accs),
        );
    }
    crate::exec::TableStorage::Grouped {
        groups: map,
        scalar_idx: Some(Default::default()),
    }
}

/// A fresh accumulator of an aggregate's kind.
fn seat(agg: &PushedAgg) -> AggAccum {
    use relate_ir::AggregateKind::*;
    match agg.kind {
        Count if matches!(agg.operand, PushedOperand::RowCount) => AggAccum::CountStar(0),
        Count => AggAccum::Count(0),
        Sum => AggAccum::Sum {
            acc: crate::eval::SumAcc::new(crate::eval::Aggregate::Sum),
            distinct: None,
        },
        Avg => AggAccum::Avg {
            acc: crate::eval::SumAcc::new(crate::eval::Aggregate::Avg),
            distinct: None,
        },
        Min => AggAccum::Extreme {
            kind: crate::eval::Extreme::Min,
            best: None,
        },
        Max => AggAccum::Extreme {
            kind: crate::eval::Extreme::Max,
            best: None,
        },
        _ => unreachable!("the test folds only count/sum/avg/min/max"),
    }
}

/// One group's finished aggregate values, in `aggs` order.
fn finished(sink: crate::exec::TableStorage) -> Vec<Vec<Value>> {
    let crate::exec::TableStorage::Grouped { groups, .. } = sink else {
        panic!("the grouped fold keeps a grouped sink")
    };
    groups
        .into_values()
        .map(|(_, accs)| accs.into_iter().map(|acc| acc.finish().unwrap()).collect())
        .collect()
}

/// 24 rows over three 8-row groups: `g` = id/8, `v` = id*10 with nulls in
/// group 1 exercised through a removed cell below.
fn three_group_store() -> (super::VortexStore, Vec<i64>) {
    let ids: Vec<i64> = (0..24).collect();
    let gs: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let vs: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let store = staged_store(4, vec![table(&ids, &[("g", gs), ("v", vs)], 8)]);
    (store, ids)
}

/// Every aggregate answers per dense group: `g`, count(*), count(v), sum(v),
/// min(v), max(v), over the same fold.
#[test]
fn the_grouped_fold_answers_every_kind_per_group() {
    let (store, ids) = three_group_store();
    let aggs = five_aggs(&store);
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let mut sink = grouped_sink(3, &aggs);
    let mask = vec![u64::MAX];
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    let answers = finished(sink);
    assert_eq!(
        answers[0],
        vec![
            Value::Int(8),
            Value::Int(8),
            Value::Int(280),
            Value::Int(0),
            Value::Int(70),
        ]
    );
    assert_eq!(
        answers[1],
        vec![
            Value::Int(8),
            Value::Int(8),
            Value::Int(920),
            Value::Int(80),
            Value::Int(150),
        ]
    );
    assert_eq!(
        answers[2],
        vec![
            Value::Int(8),
            Value::Int(8),
            Value::Int(1560),
            Value::Int(160),
            Value::Int(230),
        ]
    );
}

/// A whole row group in the candidate set answers `count`/`min`/`max` from
/// its statistics: no group column decodes and no property cell is built.
#[test]
fn the_metadata_only_fold_decodes_no_group() {
    let (store, ids) = three_group_store();
    let v_kid = carried_kid(&store, "v");
    let aggs = [
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::RowCount,
        },
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Max,
            operand: PushedOperand::Column(v_kid),
        },
    ];
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let mut sink = grouped_sink(3, &aggs);
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &[u64::MAX],
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    // No column decode means no `Column` exists for the fold to build a
    // property value from: the statistics answer every aggregate.
    assert_eq!(store.source.decodes(), 0, "no group column decoded");
    let counters = store.counters();
    assert_eq!(counters.cursor_cells, 0, "no point read");
    assert_eq!(counters.decoded_cells, 0, "no typed single cell read");
    let answers = finished(sink);
    assert_eq!(answers[2][0], Value::Int(8));
    assert_eq!(answers[2][2], Value::Int(160));
    assert_eq!(answers[2][3], Value::Int(230));
    assert_eq!(
        store.source.test_counts().zone_decodes,
        1,
        "the statistics answer decodes one zone table per (part, key)"
    );
}

/// A partial group's `count(column)` answers from its kept cells alone: a
/// group the statistics cannot answer never decodes its zone table, so a
/// scattered batch pays no whole-column statistics decode.
#[test]
fn a_partial_group_count_decodes_no_zone_table() {
    let (store, ids) = three_group_store();
    let v_kid = carried_kid(&store, "v");
    let aggs = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::Column(v_kid),
    }];
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    // Keep rows 0 and 2 only: a scattered slice of group 0, nothing else.
    let mut mask = vec![0u64];
    mask[0] = 0b101;
    let mut sink = grouped_sink(3, &aggs);
    let before = store.source.test_counts();
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    let after = store.source.test_counts();
    assert_eq!(
        after.zone_decodes - before.zone_decodes,
        0,
        "a partial group decodes no zone table"
    );
    assert_eq!(
        after.typed_buffers - before.typed_buffers,
        0,
        "the kept cells build no typed group buffer"
    );
    assert_eq!(
        store.counters().chunk_decodes,
        1,
        "one chunk read for the partial group"
    );
    let answers = finished(sink);
    assert_eq!(answers[0], vec![Value::Int(2)]);
}

/// A scattered slice of a row group (the `id(n)` list shape) reads its chunk
/// once and materializes only the kept rows' cells, never the group's whole
/// typed column; the sum still lands and the fold builds no property value
/// through `Column::value_at`.
#[test]
fn a_partial_group_decodes_and_answers_the_kept_rows() {
    let (store, ids) = three_group_store();
    let v_kid = carried_kid(&store, "v");
    let aggs = [
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::RowCount,
        },
        PushedAgg {
            kind: AggregateKind::Sum,
            operand: PushedOperand::Column(v_kid),
        },
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::Column(v_kid),
        },
    ];
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    // Keep rows 0 and 2 only: a scattered slice of group 0, nothing else.
    let mut mask = vec![0u64];
    mask[0] = 0b101;
    let mut sink = grouped_sink(3, &aggs);
    // The measurement starts at the fold: the staged store's own reads are
    // not its subject.
    let _ = crate::exec::chunk::take_value_at_calls();
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    let counters = store.counters();
    assert_eq!(
        store.source.decodes(),
        0,
        "a partial group reads its requested cells, not the whole typed column"
    );
    assert_eq!(
        counters.chunk_decodes, 1,
        "one chunk read per touched row group: sum and min share it"
    );
    assert_eq!(
        counters.decoded_cells, 4,
        "each aggregate materializes only the kept rows' cells (2 each), \
         from the one chunk read"
    );
    assert_eq!(
        crate::exec::chunk::take_value_at_calls(),
        0,
        "the fold builds no property value cell"
    );
    let answers = finished(sink);
    assert_eq!(
        answers[0],
        vec![Value::Int(2), Value::Int(20), Value::Int(0)]
    );
    assert_eq!(
        answers[1][0],
        Value::Int(0),
        "an untouched group lands nothing"
    );
    assert_eq!(answers[2][0], Value::Int(0));
}

/// A row-count-only fold answers from the mask and the dense ids: no row
/// group column is read (zero decodes) and every group's seat counts exactly
/// its rows.
#[test]
fn a_row_count_only_fold_decodes_no_group() {
    let (store, ids) = three_group_store();
    let aggs = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let mut sink = grouped_sink(3, &aggs);
    // Group 1's last two rows are out of the mask.
    let mut mask = vec![u64::MAX];
    mask[0] &= !(0b11 << 14);
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    assert_eq!(store.source.decodes(), 0, "no group column decoded");
    let answers = finished(sink);
    assert_eq!(answers[0], vec![Value::Int(8)]);
    assert_eq!(
        answers[1],
        vec![Value::Int(6)],
        "the masked rows do not count"
    );
    assert_eq!(answers[2], vec![Value::Int(8)]);
}

/// The extremum fold reads a float and a string operand's typed cells
/// directly: no `Column::value_at`, one decode per touched group, and the
/// landed answers are the kept rows' extremes.
#[test]
fn the_extremum_fold_reads_encoded_cells() {
    let ids: Vec<i64> = (0..16).collect();
    let gs: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let fs: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| Some(Value::Float(id as f64 / 2.0)))
        .collect();
    let ss: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| Some(Value::String(format!("s{id:02}").into())))
        .collect();
    let store = staged_store(4, vec![table(&ids, &[("g", gs), ("f", fs), ("s", ss)], 8)]);
    let aggs = [
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::Column(carried_kid(&store, "f")),
        },
        PushedAgg {
            kind: AggregateKind::Max,
            operand: PushedOperand::Column(carried_kid(&store, "f")),
        },
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::Column(carried_kid(&store, "s")),
        },
        PushedAgg {
            kind: AggregateKind::Max,
            operand: PushedOperand::Column(carried_kid(&store, "s")),
        },
    ];
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let _ = crate::exec::chunk::take_value_at_calls();
    let mut sink = grouped_sink(2, &aggs);
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &[u64::MAX],
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    assert_eq!(
        crate::exec::chunk::take_value_at_calls(),
        0,
        "the extremum compares the typed cells, never a Column::value_at"
    );
    assert_eq!(
        store.source.decodes(),
        2,
        "one decode per touched group: the float and the string columns share it"
    );
    let answers = finished(sink);
    assert_eq!(answers[0][0], Value::Float(0.0));
    assert_eq!(answers[0][1], Value::Float(3.5));
    assert_eq!(answers[0][2], Value::String("s00".into()));
    assert_eq!(answers[0][3], Value::String("s07".into()));
    assert_eq!(answers[1][0], Value::Float(4.0));
    assert_eq!(answers[1][1], Value::Float(7.5));
}

/// The values grouping mode folds equal key values into one group through
/// the sink's own equivalence index.
#[test]
fn the_values_grouping_folds_by_key_value() {
    let (store, ids) = three_group_store();
    let v_kid = carried_kid(&store, "v");
    let aggs = [
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::RowCount,
        },
        PushedAgg {
            kind: AggregateKind::Sum,
            operand: PushedOperand::Column(v_kid),
        },
    ];
    let values: Vec<Value> = ids.iter().map(|&id| Value::Int(id / 8)).collect();
    let mut sink = grouped_sink(3, &aggs);
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &[u64::MAX],
                pred: None,
                key: GroupKeySource::Values(&values),
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    let answers = finished(sink);
    assert_eq!(answers[0], vec![Value::Int(8), Value::Int(280)]);
    assert_eq!(answers[2], vec![Value::Int(8), Value::Int(1560)]);
}

/// A float `sum` and an unopened group decline the batch and land nothing;
/// a string `sum` declines the same way (the decoded fold reports its type
/// error).
#[test]
fn the_declined_shapes_land_nothing() {
    let ids: Vec<i64> = (0..24).collect();
    let gs: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let fs: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| Some(Value::Float(id as f64)))
        .collect();
    let ss: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| Some(Value::String(format!("s{id}").into())))
        .collect();
    let float_store = staged_store(4, vec![table(&ids, &[("g", gs.clone()), ("f", fs)], 8)]);
    let string_store = staged_store(4, vec![table(&ids, &[("g", gs.clone()), ("f", ss)], 8)]);
    let float_kid = carried_kid(&float_store, "f");
    let string_kid = carried_kid(&string_store, "f");
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    for (store, kid) in [(&float_store, float_kid), (&string_store, string_kid)] {
        let aggs = [PushedAgg {
            kind: AggregateKind::Sum,
            operand: PushedOperand::Column(kid),
        }];
        let mut sink = grouped_sink(3, &aggs);
        assert!(
            !store
                .fold(
                    FoldRequest {
                        ts: 4,
                        ids: &ids,
                        mask: &[u64::MAX],
                        pred: None,
                        key: GroupKeySource::Ids(&dense),
                        aggs: &aggs,
                        residual_keys: None,
                    },
                    &mut sink,
                )
                .unwrap(),
            "a non-integer sum declines"
        );
        assert_eq!(
            finished(sink)[0][0],
            Value::Int(0),
            "a decline lands nothing"
        );
    }
    // A group the caller never opened declines before landing.
    let aggs = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let mut sink = grouped_sink(2, &aggs);
    assert!(!store_not_opened(&float_store, &ids, &dense, &aggs, &mut sink).unwrap());
}

/// The fold over a sink missing one dense group. Free function so the
/// test above keeps one borrow at a time.
fn store_not_opened(
    store: &super::VortexStore,
    ids: &[i64],
    dense: &[u32],
    aggs: &[PushedAgg],
    sink: &mut crate::exec::TableStorage,
) -> relate_core::Result<bool> {
    store.fold(
        FoldRequest {
            ts: 4,
            ids,
            mask: &[u64::MAX],
            pred: None,
            key: GroupKeySource::Ids(dense),
            aggs,
            residual_keys: None,
        },
        sink,
    )
}

/// 16 rows over two 8-row groups with `g` always present, `a` absent on a
/// seventh of the rows and `b` on the even ones — plus the caller's residual
/// key count (one residual key on the first group's rows, none on the
/// second's). The key-count operand folds the carried columns' validity plus
/// the residual count: the whole group's rows are contiguous, so each
/// carried column's typed buffer decodes once per group, no per-cell read
/// materializes a property, and no `Column::value_at` runs.
fn key_count_store() -> (super::VortexStore, Vec<i64>) {
    let ids: Vec<i64> = (0..16).collect();
    let gs: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let as_: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| (id % 8 != 3).then_some(Value::Int(id)))
        .collect();
    let bs: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| (id % 2 == 1).then_some(Value::Int(id)))
        .collect();
    let store = staged_store(4, vec![table(&ids, &[("g", gs), ("a", as_), ("b", bs)], 8)]);
    (store, ids)
}

/// The residual key counts the tests hand the fold: the first group's rows
/// carry one key the store does not, the second group's none.
fn key_count_residual(ids: &[i64]) -> Vec<u32> {
    ids.iter().map(|&id| if id < 8 { 1 } else { 0 }).collect()
}

/// Four key-count aggregates over the same fold: sum, count, min and max of
/// `size(keys(n))`.
fn key_count_aggs() -> [PushedAgg; 4] {
    [
        PushedAgg {
            kind: AggregateKind::Sum,
            operand: PushedOperand::KeyCount,
        },
        PushedAgg {
            kind: AggregateKind::Count,
            operand: PushedOperand::KeyCount,
        },
        PushedAgg {
            kind: AggregateKind::Min,
            operand: PushedOperand::KeyCount,
        },
        PushedAgg {
            kind: AggregateKind::Max,
            operand: PushedOperand::KeyCount,
        },
    ]
}

/// The key-count fold answers every group from the carried columns' validity
/// plus the residual record: one typed buffer decode per touched group per
/// carried column, no per-cell materialization and no `Column::value_at`.
#[test]
fn the_key_count_fold_counts_validity_and_residual_with_no_cell() {
    let (store, ids) = key_count_store();
    let residual = key_count_residual(&ids);
    let aggs = key_count_aggs();
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let mut sink = grouped_sink(2, &aggs);
    let _ = crate::exec::chunk::take_value_at_calls();
    let cells = store.counters().decoded_cells;
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &[u64::MAX],
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: Some(&residual),
            },
            &mut sink,
        )
        .unwrap());
    // Group 0: g always, a on 7 of 8, b on 4 of 8, one residual key each —
    // 3, 4, 3, 3, 3, 4, 3, 4 keys. Group 1: g always, a on 7 of 8, b on 4
    // of 8, no residual — 2, 3, 2, 2, 2, 3, 2, 3.
    let answers = finished(sink);
    assert_eq!(
        answers[0],
        vec![Value::Int(27), Value::Int(8), Value::Int(3), Value::Int(4)]
    );
    assert_eq!(
        answers[1],
        vec![Value::Int(19), Value::Int(8), Value::Int(2), Value::Int(3)]
    );
    // g, a and b are the carried columns: one typed buffer and one chunk
    // read per touched group per column, and not one materialized cell.
    assert_eq!(
        store.source.decodes(),
        6,
        "one typed buffer per touched group per carried column"
    );
    assert_eq!(
        store.counters().chunk_decodes,
        6,
        "one chunk read per touched group per carried column"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        0,
        "a whole-group key count reads no single cell"
    );
    assert_eq!(
        crate::exec::chunk::take_value_at_calls(),
        0,
        "the key count builds no property value"
    );
}

/// A scattered key-count fold reads only its kept rows' cells, one per
/// carried column — the `id(n)` list bound — and still folds the residual
/// record in.
#[test]
fn a_scattered_key_count_fold_reads_the_kept_cells() {
    let (store, ids) = key_count_store();
    let residual = key_count_residual(&ids);
    let aggs = key_count_aggs();
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    // Rows 0, 1 and 5 of group 0: a contiguous pair and a gap.
    let mut mask = vec![0u64, 0];
    mask[0] = 0b10_0011;
    let mut sink = grouped_sink(2, &aggs);
    let _ = crate::exec::chunk::take_value_at_calls();
    let cells = store.counters().decoded_cells;
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: None,
                key: GroupKeySource::Ids(&dense),
                aggs: &aggs,
                residual_keys: Some(&residual),
            },
            &mut sink,
        )
        .unwrap());
    // Row 0: g + a + residual = 3; row 1: g + a + b + residual = 4; row 5:
    // g + a + b + residual = 4.
    let answers = finished(sink);
    assert_eq!(
        answers[0],
        vec![Value::Int(11), Value::Int(3), Value::Int(3), Value::Int(4)]
    );
    assert_eq!(
        store.source.decodes(),
        0,
        "a scattered slice decodes no whole group column"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        9,
        "three kept rows of three carried columns, one cell each"
    );
    assert_eq!(
        crate::exec::chunk::take_value_at_calls(),
        0,
        "the scattered key count builds no property value either"
    );
}

/// A key-count operand without its residual counts (and residual counts
/// without a key-count operand) is a broken seam: a typed error, never a
/// silently short count.
#[test]
fn a_key_count_fold_needs_its_residual_counts() {
    let (store, ids) = key_count_store();
    let aggs = key_count_aggs();
    let dense: Vec<u32> = ids.iter().map(|&id| (id / 8) as u32).collect();
    let mut sink = grouped_sink(2, &aggs);
    let missing = store.fold(
        FoldRequest {
            ts: 4,
            ids: &ids,
            mask: &[u64::MAX],
            pred: None,
            key: GroupKeySource::Ids(&dense),
            aggs: &aggs,
            residual_keys: None,
        },
        &mut sink,
    );
    assert!(missing.is_err(), "a key count needs the residual counts");

    let plain = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let mut sink = grouped_sink(2, &plain);
    let residual = key_count_residual(&ids);
    let extra = store.fold(
        FoldRequest {
            ts: 4,
            ids: &ids,
            mask: &[u64::MAX],
            pred: None,
            key: GroupKeySource::Ids(&dense),
            aggs: &plain,
            residual_keys: Some(&residual),
        },
        &mut sink,
    );
    assert!(
        extra.is_err(),
        "residual counts without a key-count operand are a broken seam"
    );
}

/// `sum(size(keys(n)))` answers through the pushed key-count fold end to
/// end: the executor classifies the builtin shape, hands the store the
/// compact residuals, and the store folds the carried columns' validity —
/// no `Column::value_at` runs and no per-row property map is built. The
/// graph's own records stay unstripped here (the loader strips them in
/// production), so the residual count exercises the "a compact key the
/// store carries is the store's own copy, never a second key" exclusion
/// beside a genuine residual (`id`) the store does not carry.
#[test]
fn sum_size_of_keys_folds_through_the_store() {
    use std::sync::Arc;

    use crate::exec::test_support::Builder;

    let builder = Builder::new();
    for i in 0..16i64 {
        let props = if i % 4 == 3 {
            // A row the promoted `a` column leaves absent.
            vec![("b", Value::String(format!("s{i}").into()))]
        } else {
            vec![
                ("a", Value::Int(i)),
                ("b", Value::String(format!("s{i}").into())),
            ]
        };
        builder.prop_node(&format!("n{i}"), &["K"], &props);
    }
    let graph = builder.done();

    // The part's columns mirror the graph's rows; the store answers at any
    // timestamp (its base is the graph's zero).
    let ids: Vec<i64> = (0..16).collect();
    let as_: Vec<Option<Value>> = (0..16i64)
        .map(|i| (i % 4 != 3).then_some(Value::Int(i)))
        .collect();
    let bs: Vec<Option<Value>> = (0..16i64)
        .map(|i| Some(Value::String(format!("s{i}").into())))
        .collect();
    let store = Arc::new(super::VortexStore::new(0));
    store.push_part(table(&ids, &[("a", as_), ("b", bs)], 8), |name| {
        graph
            .interned_id(name)
            .unwrap_or_else(|| panic!("{name:?} is interned by the seeded rows"))
            .raw()
    });
    assert!(graph.attach_prop_store(Arc::clone(&store) as Arc<dyn PropStore>));

    let _ = crate::exec::chunk::take_value_at_calls();
    let result = crate::exec::test_support::exec_cypher(
        &graph,
        "MATCH (n:K) RETURN sum(size(keys(n))) AS v, sum(size(keys(properties(n)))) AS w",
    );
    // The builder gives every node an `id` property (residual — the store
    // carries `a` and `b` only): twelve rows carry both columns, four carry
    // `b` alone, so every row counts its `id` plus 1 or 2: 44.
    assert_eq!(result.rows[0][0], Value::Int(44));
    assert_eq!(result.rows[0][1], Value::Int(44));
    assert!(
        store.pushdown_counters().fold_pushed > 0,
        "the key count reached the store fold"
    );
    assert_eq!(
        crate::exec::chunk::take_value_at_calls(),
        0,
        "the key count builds no property value"
    );
}
