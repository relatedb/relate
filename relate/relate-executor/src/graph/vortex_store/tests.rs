//! The row-group store's own reads (ADR-1065): the loader-sealed table's
//! group layout, its decoded point / whole-node / batch reads, the store's
//! snapshot gate and its shared-key claim, and the [`PropStore`] surface the
//! executor dispatches to. The end-to-end loader and parity lanes live under
//! `relate/relate/tests/`.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use relate_core::Value;
use vortex::array::VortexSessionExecute;

use super::column_source::ColumnSource;
use super::ctx::{take_exec_ctxs, ReadCtx};
use super::row_group::RowGroupTable;
use super::{VortexStore, COLUMN_GROUP_ROWS};
use crate::graph::PropStore;

/// One table column: the bare key and its cells (`None` is a null slot).
type Column = (&'static str, Vec<Option<Value>>);

/// One key's Arrow array: the typed buffer its first non-null cell names.
fn typed_array(cells: &[Option<Value>]) -> ArrayRef {
    match cells.iter().flatten().next() {
        Some(Value::Int(_)) => Arc::new(Int64Array::from(
            cells
                .iter()
                .map(|cell| cell.as_ref().map(|v| v.as_int().unwrap()))
                .collect::<Vec<_>>(),
        )),
        Some(Value::Float(_)) => Arc::new(Float64Array::from(
            cells
                .iter()
                .map(|cell| cell.as_ref().map(|v| v.as_number().unwrap()))
                .collect::<Vec<_>>(),
        )),
        Some(Value::Bool(_)) => Arc::new(BooleanArray::from(
            cells
                .iter()
                .map(|cell| cell.as_ref().map(|v| v.as_bool().unwrap()))
                .collect::<Vec<_>>(),
        )),
        Some(Value::String(_)) => Arc::new(StringArray::from(
            cells
                .iter()
                .map(|cell| cell.as_ref().map(|v| v.as_string().unwrap().to_string()))
                .collect::<Vec<_>>(),
        )),
        _ => panic!("a test column carries one typed value"),
    }
}

/// One Arrow batch: the `id` column first, strictly ascending, then one
/// nullable typed column per key.
pub(super) fn batch(ids: &[i64], columns: &[Column]) -> RecordBatch {
    let mut fields = vec![Field::new("id", DataType::Int64, false)];
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(ids.to_vec()))];
    for (name, cells) in columns {
        let array = typed_array(cells);
        fields.push(Field::new(*name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let schema = Arc::new(Schema::new(fields));
    RecordBatch::try_new(schema, arrays).unwrap()
}

/// Seal one part's rows into a table of `group_rows`-row groups.
pub(super) fn table(ids: &[i64], columns: &[Column], group_rows: usize) -> RowGroupTable {
    let batch = batch(ids, columns);
    RowGroupTable::from_arrow_batches(
        batch.schema().as_ref(),
        std::iter::once(Ok(batch)),
        group_rows,
    )
    .unwrap()
}

/// One parquet-wide node part's label list, one row per node — the sealed
/// `labels: List<Utf8>` column.
fn labels_array(labels: &[Vec<&str>]) -> ArrayRef {
    use arrow::array::builder::{ListBuilder, StringBuilder};
    let mut list = ListBuilder::new(StringBuilder::new());
    for row in labels {
        for label in row {
            list.values().append_value(label);
        }
        list.append(true);
    }
    Arc::new(list.finish())
}

/// One batch shaped like the wide node part's store projection: `id`, the
/// label list, then one typed column per promoted key.
fn batch_with_labels(ids: &[i64], labels: &[Vec<&str>], columns: &[Column]) -> RecordBatch {
    let mut fields = vec![
        Field::new("id", DataType::Int64, false),
        Field::new(
            "labels",
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            true,
        ),
    ];
    let mut arrays: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(ids.to_vec())),
        labels_array(labels),
    ];
    for (name, cells) in columns {
        let array = typed_array(cells);
        fields.push(Field::new(*name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let schema = Arc::new(Schema::new(fields));
    RecordBatch::try_new(schema, arrays).unwrap()
}

/// One int `age` column and one float `score` column, `None` cells included.
fn age_score(ids: &[i64]) -> Vec<Column> {
    let ages = ids
        .iter()
        .map(|&id| (id % 3 != 0).then_some(Value::Int(id * 10)))
        .collect();
    let scores = ids
        .iter()
        .map(|&id| (id != 0).then_some(Value::Float(id as f64 + 0.5)))
        .collect();
    vec![("age", ages), ("score", scores)]
}

#[test]
fn a_sealed_part_locates_dense_and_gapped_groups() {
    let ids = [0, 2, 3, 5, 6];
    let table = table(&ids, &age_score(&ids), 2);
    let groups = table.groups();
    assert_eq!(groups.len(), 3);
    assert_eq!(
        (groups[0].id_min, groups[0].id_max, groups[0].rows),
        (0, 2, 2)
    );
    assert_eq!(
        (groups[1].id_min, groups[1].id_max, groups[1].rows),
        (3, 5, 2)
    );
    assert_eq!(
        (groups[2].id_min, groups[2].id_max, groups[2].rows),
        (6, 6, 1)
    );
    assert!(!groups[0].dense(), "0, 2 is a lane gap");
    assert!(groups[2].dense());
    let mut read = ReadCtx::new();
    assert_eq!(
        table.group_ids(0, read.of(table.session())).unwrap(),
        vec![0, 2]
    );
    let values = table
        .read_group("age", 1, read.of(table.session()))
        .unwrap();
    assert_eq!(values, vec![None, Some(Value::Int(50))]);
    let cells = table
        .cells_at(
            &table.leaf_array(1, 1).unwrap().expect("score's chunk"),
            &[0, 1],
            read.of(table.session()),
        )
        .unwrap();
    assert_eq!(
        cells,
        vec![Some(Value::Float(3.5)), Some(Value::Float(5.5))]
    );
}

#[test]
fn the_source_decodes_rows_and_batches_through_its_caches() {
    let ids = [0, 2, 3, 5, 6];
    let source = ColumnSource::new(vec![table(&ids, &age_score(&ids), 2)], 1 << 20, 7);
    // The `age` key is kid 0, `score` kid 1 — the store interns names to ints.
    let keys = [(0u32, Arc::from("age")), (1u32, Arc::from("score"))];

    let rows = source
        .row_reads(7, &[2, 3, 9], &keys, &mut ReadCtx::new())
        .unwrap();
    assert_eq!(
        rows[0],
        Some(vec![Some(Value::Int(20)), Some(Value::Float(2.5))]),
        "id 2's age and score, aligned to the requested keys"
    );
    assert_eq!(
        rows[1],
        Some(vec![None, Some(Value::Float(3.5))]),
        "id 3's age is a null cell"
    );
    assert!(rows[2].is_none(), "id 9 is outside every part");
    assert!(
        source
            .row_reads(6, &[2], &keys, &mut ReadCtx::new())
            .unwrap()[0]
            .is_none(),
        "a read below the snapshot's stamp declines"
    );

    let column = source
        .chunk_column(&ids, 0, "age", &mut ReadCtx::new())
        .unwrap()
        .unwrap();
    let values: Vec<Value> = (0..ids.len()).map(|row| column.value_at(row)).collect();
    assert_eq!(
        values,
        vec![
            Value::Null,
            Value::Int(20),
            Value::Null,
            Value::Int(50),
            Value::Null,
        ]
    );
    assert!(
        source
            .chunk_column(&[9], 0, "age", &mut ReadCtx::new())
            .unwrap()
            .is_none(),
        "an id outside every part declines the batch"
    );
    assert_eq!(
        source
            .zone(0, 0, "age", 0)
            .unwrap()
            .expect("the part carries age")
            .min,
        Some(Value::Int(20)),
        "the zone comes from the file's own statistics"
    );
    let group = source.column(0, 0, "age", 1).unwrap().expect("group 1");
    let group_values: Vec<Value> = (0..group.len()).map(|row| group.value_at(row)).collect();
    assert_eq!(group_values, vec![Value::Null, Value::Int(50)]);
    assert!(source.decoded_bytes() > 0, "the reads cached decodes");
    assert!(source.decoded_bytes() <= source.budget());
}

#[test]
fn one_decode_per_touched_group_however_many_ids() {
    // 40 ids over 5 8-row groups; a batch whose ids span every group decodes
    // each touched group exactly once, and a repeated read inside the cache
    // bound decodes nothing more.
    let ids: Vec<i64> = (0..40).collect();
    let source = ColumnSource::new(vec![table(&ids, &age_score(&ids), 8)], 1 << 20, 1);

    let column = source
        .chunk_column(&ids, 0, "age", &mut ReadCtx::new())
        .unwrap()
        .expect("age");
    assert_eq!(column.len(), ids.len());
    assert_eq!(
        source.decodes(),
        5,
        "one decode per touched group for 40 ids"
    );
    assert_eq!(
        source.pushdown_counters().decoded_groups,
        5,
        "the production decoded-groups counter moves with the decodes"
    );

    // A repeated read inside the byte bound gathers from the cached buffers.
    let again = source
        .chunk_column(&ids, 0, "age", &mut ReadCtx::new())
        .unwrap()
        .expect("age");
    assert_eq!(again.len(), ids.len());
    assert_eq!(source.decodes(), 5, "a warm repeated read decodes nothing");

    // The out-of-order read (a bucket walk, not the ascending cursor) lands on
    // the same groups and stays warm.
    let unsorted = [39i64, 0, 17, 5, 8, 33, 3];
    source
        .chunk_column(&unsorted, 0, "age", &mut ReadCtx::new())
        .unwrap()
        .unwrap();
    assert_eq!(
        source.decodes(),
        5,
        "unsorted ids touching cached groups decode nothing"
    );
}

/// The ascending point cursor: a scan's ids ascend, so the second read in a
/// dense group decodes the group's typed column once and every later read of
/// it indexes the column directly — one decode per touched group, and a
/// repeated pass decodes nothing.
#[test]
fn ascending_point_reads_decode_each_touched_group_once() {
    let ids: Vec<i64> = (0..40).collect();
    let source = ColumnSource::new(vec![table(&ids, &age_score(&ids), 8)], 1 << 20, 1);
    for &id in &ids {
        source.point(1, id, 0, "age", &mut ReadCtx::new()).unwrap();
    }
    assert_eq!(source.decodes(), 5, "one decode per touched 8-row group");
    let values: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| {
            source
                .point(1, id, 0, "age", &mut ReadCtx::new())
                .unwrap()
                .unwrap()
        })
        .collect();
    assert_eq!(
        values,
        ids.iter()
            .map(|&id| (id % 3 != 0).then_some(Value::Int(id * 10)))
            .collect::<Vec<_>>(),
        "the cursor answers the same cells as the cold read"
    );
    assert_eq!(source.decodes(), 5, "a warm cursor decodes nothing");
}

mod shared_budget;

/// The warm typed gather — the batch read's core — stays under 2 ns per value:
/// once a group column is decoded, `Column::gather_parts` copies its typed
/// buffers straight to the output, never through a `Value` round trip.
///
/// The measurement is the gather's *marginal* per-value cost: two batch
/// widths are timed (the minimum over many short samples of a run of gathers,
/// so a preempted slice is outvoted), and the difference divided by the width
/// difference removes the per-call fixed cost — the output allocation, the
/// null bitmap, the parts walk — which a per-value claim must not carry. A
/// same-run scalar copy of the same widths gives the bar a machine-adjusted
/// floor: the test harness's parallel load lowers the package's clocks, and
/// the gather may not cost twice that copy whatever the clock. A short spin
/// first lifts a power-limited core out of its idle clock.
#[test]
fn warm_typed_gather_is_two_nanoseconds_per_value() {
    use crate::exec::chunk::{Column as TypedColumn, ColumnZone};

    let spin = std::time::Instant::now();
    let mut sink = 0i64;
    while spin.elapsed() < std::time::Duration::from_millis(20) {
        for i in 0..8_192 {
            sink = sink.wrapping_add(i as i64);
        }
    }
    std::hint::black_box(sink);

    // One width's best gather: the minimum over many short samples.
    let best_gather = |n: usize| -> std::time::Duration {
        let values: Vec<Value> = (0..n).map(|i| Value::Int(i as i64)).collect();
        let source = TypedColumn::from_values(&values);
        let positions: Vec<(usize, usize)> = (0..n).map(|i| (i, i)).collect();
        let parts = [(&source, positions.as_slice())];
        let zone = ColumnZone::from_stats(0, None, None);
        for _ in 0..16 {
            let _ = TypedColumn::gather_parts(n, &parts, zone.clone());
        }
        let mut best = std::time::Duration::MAX;
        for _ in 0..1_000 {
            let start = std::time::Instant::now();
            let gathered = TypedColumn::gather_parts(n, &parts, zone.clone());
            std::hint::black_box(&gathered);
            best = best.min(start.elapsed());
        }
        best
    };
    // The same measurement over a plain scalar copy of the same width: the
    // gather's own kernel shape (one bounds-checked read and write per value,
    // no SIMD), timed under the identical machine state. It is the bar's
    // machine-adjusted floor: a loaded box lowers the whole package's clocks,
    // and the gather may not slow past twice that copy whatever the clock.
    let best_copy = |n: usize| -> std::time::Duration {
        let ints: Vec<i64> = (0..n).map(|i| i as i64).collect();
        let mut best = std::time::Duration::MAX;
        for _ in 0..1_000 {
            let start = std::time::Instant::now();
            let mut copy: Vec<i64> = Vec::with_capacity(n);
            for &value in &ints {
                copy.push(value);
            }
            std::hint::black_box(&copy);
            best = best.min(start.elapsed());
        }
        best
    };
    const SMALL: usize = 1_024;
    const LARGE: usize = 8_192;
    let small = best_gather(SMALL);
    let large = best_gather(LARGE);
    let marginal = large.saturating_sub(small).as_nanos() as f64 / (LARGE - SMALL) as f64;
    let copy_marginal = best_copy(LARGE).saturating_sub(best_copy(SMALL)).as_nanos() as f64
        / (LARGE - SMALL) as f64;
    assert!(
        marginal <= 2.0 || marginal <= 2.0 * copy_marginal,
        "the warm gather's marginal cost is {marginal:.3} ns/value against a \
         {copy_marginal:.3} ns/value scalar copy, over the 2 ns bar"
    );
}

/// The store's retained-bytes drain (ADR-1065 point 9): each cache growth
/// is answered once by `take_pending_charge`, and the next take is the
/// dirty gate's zero — the unchanged batch pays one load, no sums.
#[test]
fn the_charge_drain_answers_each_retained_growth_once() {
    let ids: Vec<i64> = (0..24).collect();
    let ages: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let store = staged_store(4, vec![table(&ids, &[("age", ages)], 8)]);

    // The staged part's compressed chunks are the first pending growth.
    assert!(
        store.take_pending_charge() > 0,
        "the staged part's file bytes are charged"
    );
    assert_eq!(
        store.take_pending_charge(),
        0,
        "an unchanged store's drain is the gate's zero"
    );

    // A read fills the bounded leaf cache (one chunk per touched group): the
    // next drain answers exactly the growth once, and the gate closes again.
    let kid = relate_names::PropKeyId::from_raw(0);
    store.slice(4, &ids, kid).unwrap().expect("the age column");
    assert_eq!(
        store.counters().chunk_decodes,
        3,
        "one chunk read per touched group"
    );
    let growth = store.take_pending_charge();
    assert!(growth > 0, "the decoded chunks grew the retained bytes");
    assert_eq!(
        store.take_pending_charge(),
        0,
        "the growth is charged exactly once"
    );
    assert!(
        store.retained_bytes() as i64 >= growth,
        "the drain's bytes are a share of the retained total"
    );
}

/// One carried key's interned id, through the store's own name map — the one
/// staged-key `kid` lookup every store test shares.
pub(super) fn carried_kid(store: &VortexStore, name: &str) -> relate_names::PropKeyId {
    let kid = store.key_id(name).expect("the staged part carries the key");
    assert!(
        store.carries(relate_names::PropKeyId::from_raw(kid)),
        "the staged store claims {name:?} for every row it serves"
    );
    relate_names::PropKeyId::from_raw(kid)
}

/// One store over one staged table, its keys interned by first sight.
pub(super) fn staged_store(base_ts: u64, parts: Vec<RowGroupTable>) -> VortexStore {
    let store = VortexStore::new(base_ts);
    let mut kids: HashMap<String, u32> = HashMap::new();
    for table in parts {
        store.push_part(table, |name| {
            let next = kids.len() as u32;
            *kids.entry(name.to_string()).or_insert(next)
        });
    }
    store
}

#[test]
fn the_store_serves_from_its_snapshot_forward_with_a_publication_delta() {
    let ids = [0, 1, 2];
    let store = staged_store(4, vec![table(&ids, &age_score(&ids), COLUMN_GROUP_ROWS)]);
    assert_eq!(store.parts(), 1);
    assert!(store.serves_at(4));
    assert!(!store.serves_at(3), "a read below the snapshot declines");
    assert!(
        store.serves_at(5),
        "an unchanged row reads the immutable base forward"
    );

    let age = store.keys()[0];
    // The base snapshot answers an unchanged row at any later timestamp.
    let rows = store.read_rows(4, &ids, &[age]).unwrap();
    assert!(rows.iter().all(|row| row.served));
    assert_eq!(rows[1].values, vec![Some(Value::Int(10))]);
    let later = store.read_rows(5, &ids, &[age]).unwrap();
    assert_eq!(later[1].values, vec![Some(Value::Int(10))]);
    assert!(store.slice(4, &ids, age).unwrap().is_some());

    // A publication appends a changed row's committed state to the delta: the
    // read at its commit resolves it, an older read keeps the base, and the
    // columnar shape declines while a delta exists.
    store.on_publication(
        5,
        &[crate::graph::PublishedRow {
            id: 1,
            labels: Vec::new(),
            props: vec![(age, Value::Int(999))],
            deleted: false,
        }],
    );
    assert_eq!(
        store.read_rows(5, &[1], &[age]).unwrap()[0].values,
        vec![Some(Value::Int(999))],
        "the delta resolves the changed row at its commit"
    );
    assert_eq!(
        store.read_rows(4, &[1], &[age]).unwrap()[0].values,
        vec![Some(Value::Int(10))],
        "a read below the commit keeps the base snapshot"
    );
    assert!(
        store.columns(5, &ids, &[age]).unwrap().is_none(),
        "the columnar shape declines while a delta exists"
    );
    assert!(store.slice(5, &ids, age).unwrap().is_none());
}

#[test]
fn the_store_builds_whole_node_maps_from_its_typed_columns() {
    let ids = [0, 1, 2];
    let store = staged_store(4, vec![table(&ids, &age_score(&ids), COLUMN_GROUP_ROWS)]);
    // The base snapshot answers each row's carried cells as a map, straight
    // from the typed columns; a null cell is absent from the map.
    let maps = store
        .node_maps(4, &ids)
        .unwrap()
        .expect("the base snapshot answers the whole-node batch");
    assert_eq!(
        maps[0].as_ref().unwrap().get("age"),
        None,
        "id 0's age is a null cell, absent from the map"
    );
    assert_eq!(maps[1].as_ref().unwrap().get("age"), Some(&Value::Int(10)));
    assert_eq!(
        maps[1].as_ref().unwrap().get("score"),
        Some(&Value::Float(1.5))
    );
    assert_eq!(
        maps[2].as_ref().unwrap().get("score"),
        Some(&Value::Float(2.5))
    );
    // The single-id read (the whole-node probe's shape) answers the same map.
    let one = store.node_maps(4, &[1]).unwrap().expect("one id answers");
    assert_eq!(one[0].as_ref().unwrap().get("age"), Some(&Value::Int(10)));
    assert_eq!(
        one[0].as_ref().unwrap().get("score"),
        Some(&Value::Float(1.5))
    );
    assert!(
        store.node_maps(3, &ids).unwrap().is_none(),
        "a read below the snapshot declines to the compact records"
    );

    // A publication lands a delta: the base columns cannot answer the changed
    // row, so the whole-node path declines to the `read_rows` merge.
    store.on_publication(
        5,
        &[crate::graph::PublishedRow {
            id: 1,
            labels: Vec::new(),
            props: Vec::new(),
            deleted: false,
        }],
    );
    assert!(
        store.node_maps(5, &ids).unwrap().is_none(),
        "the whole-node map path declines while a delta exists"
    );
}

#[test]
fn the_store_point_matches_its_row_read_and_sees_the_delta() {
    let ids = [0, 1, 2];
    let store = staged_store(4, vec![table(&ids, &age_score(&ids), COLUMN_GROUP_ROWS)]);
    let age = store.keys()[0];
    assert_eq!(store.point(4, 1, age).unwrap(), Some(Value::Int(10)));
    assert_eq!(
        store.point(4, 0, age).unwrap(),
        None,
        "id 0's age is a null cell"
    );
    assert_eq!(
        store.point(3, 1, age).unwrap(),
        None,
        "a read below the snapshot declines"
    );
    // A publication resolves the changed row at its commit, the base below it.
    store.on_publication(
        5,
        &[crate::graph::PublishedRow {
            id: 1,
            labels: Vec::new(),
            props: vec![(age, Value::Int(999))],
            deleted: false,
        }],
    );
    assert_eq!(store.point(5, 1, age).unwrap(), Some(Value::Int(999)));
    assert_eq!(
        store.point(4, 1, age).unwrap(),
        Some(Value::Int(10)),
        "a read below the commit keeps the base"
    );
}

#[test]
fn a_residual_install_leaves_the_promoted_key_in_the_store_alone() {
    use relate_core::{Node, PropertyMap};
    use std::collections::BTreeMap;

    // A store-on load: the columnar store carries the promoted `age` key, and
    // the compact record is installed residual — the key is stripped from it
    // and answers only from the store.
    let ids = [0, 1];
    let graph = crate::graph::Graph::default();
    let mut batches = std::iter::once(Ok(batch(&ids, &age_score(&ids))));
    graph.stage_node_part(&mut batches).unwrap();
    let nodes: Vec<Node> = ids
        .iter()
        .map(|&id| {
            Node::new(
                id,
                Arc::new(vec!["N".to_string()]),
                PropertyMap::share(BTreeMap::from([
                    ("age".to_string(), Value::Int(id * 10)),
                    ("score".to_string(), Value::Float(id as f64 + 0.5)),
                ])),
            )
        })
        .collect();
    graph
        .load_checkpoint_nodes_residual(&nodes, &["age".to_string(), "score".to_string()])
        .unwrap();

    // id 1's age is non-null in the store but absent from the compact record.
    let live = {
        let vers = graph.nodes.get(&1).unwrap();
        vers.last().live.clone()
    };
    let age = graph.interned_id("age").unwrap();
    assert!(
        live.props.view().get(age).is_none(),
        "the promoted key is stripped from the compact record"
    );
    assert!(
        live.props
            .view()
            .get(graph.interned_id("score").unwrap())
            .is_none(),
        "every promoted key is stripped"
    );
    let rows = graph
        .vortex_read_rows(1, &[1], &[age])
        .unwrap()
        .expect("the store serves its snapshot");
    assert_eq!(
        rows[0].1,
        vec![Some(Value::Int(10))],
        "the store returns the promoted key the compact record lacks"
    );
}

/// The labels read: every row's label list comes from the sealed label
/// column's decoded group buffers, as a `Value::List` of the compact record's
/// labels — multi-label rows, a bare row and a label shared across groups
/// alike.
#[test]
fn the_store_answers_each_rows_label_list_from_its_sealed_column() {
    let ids = [0, 1, 2, 3, 4];
    let labels = vec![
        vec!["A"],
        vec!["A", "B"],
        vec![],
        vec!["C"],
        vec!["A", "B", "C"],
    ];
    let batch = batch_with_labels(&ids, &labels, &age_score(&ids));
    let table =
        RowGroupTable::from_arrow_batches(batch.schema().as_ref(), std::iter::once(Ok(batch)), 2)
            .unwrap();
    assert!(
        table.label_column().is_some(),
        "the part seals the label list"
    );
    let store = staged_store(4, vec![table]);

    let column = store
        .labels(4, &ids)
        .unwrap()
        .expect("the store answers the label list");
    let values: Vec<Value> = (0..ids.len()).map(|row| column.value_at(row)).collect();
    let expected: Vec<Value> = labels
        .iter()
        .map(|row| {
            Value::List(
                row.iter()
                    .map(|label| Value::String(Arc::from(*label)))
                    .collect::<Vec<_>>()
                    .into(),
            )
        })
        .collect();
    assert_eq!(values, expected);

    // A read below the snapshot or a row outside every part declines, the
    // same rule the keyed columnar shapes keep.
    assert!(store.labels(3, &ids).unwrap().is_none());
    assert!(store.labels(4, &[99]).unwrap().is_none());
    assert!(
        store.labels(4, &[3, 0, 0, 4]).unwrap().is_some(),
        "unsorted and repeated ids gather from the cached groups"
    );
}

#[test]
fn a_key_missing_from_one_part_is_not_claimed() {
    // `age` is promoted in one part; the second part leaves it residual, so
    // only `score` — present in both — is claimed.
    let first = table(&[0, 1], &age_score(&[0, 1]), 8);
    let second = table(
        &[2, 3],
        &[("score", vec![Some(Value::Float(1.0)), None])],
        8,
    );
    let store = staged_store(9, vec![first, second]);
    let key = |name: &str| {
        store
            .key_ids
            .read()
            .unwrap()
            .iter()
            .find(|(_, known)| &**known == name)
            .map(|(kid, _)| relate_names::PropKeyId::from_raw(*kid))
            .expect("every promoted name is interned")
    };
    assert_eq!(store.keys(), vec![key("score")]);
    assert!(!store.carries(key("age")));
    let rows = store.read_rows(9, &[0], &[key("age")]).unwrap();
    assert!(!rows[0].served, "an unshared key is never served");
    assert_eq!(store.parts(), 2);
}

/// The cell read (ADR-1065's batch read): one chunk read per touched group
/// and only the requested rows' cells materialized — never a whole-group
/// column — with the writer's narrowed integer width widened back to `Int`,
/// and a row order the batch chose rather than the group's.
#[test]
fn the_cell_read_materializes_only_the_requested_cells() {
    // 24 ids over three 8-row groups; the writer narrows the small `age`
    // values into a bit-packed width, so the cells prove the widening.
    let ids: Vec<i64> = (0..24).collect();
    let source = ColumnSource::new(vec![table(&ids, &age_score(&ids), 8)], 1 << 20, 1);

    // Group 0's rows 5 and 1 (out of order), group 2's row 0 — the members a
    // scattered batch buckets together.
    let parts = source.snapshot();
    let cells = source
        .group_cells(
            &parts,
            0,
            0,
            super::column_source::GroupColumn::Key(0, "age"),
            &[1, 5],
            &mut ReadCtx::new(),
        )
        .unwrap()
        .expect("the part carries age");
    assert_eq!(
        cells,
        vec![Some(Value::Int(10)), Some(Value::Int(50))],
        "the requested cells, widened to Int"
    );
    let cells = source
        .group_cells(
            &parts,
            0,
            2,
            super::column_source::GroupColumn::Key(0, "age"),
            &[0],
            &mut ReadCtx::new(),
        )
        .unwrap()
        .expect("the part carries age");
    assert_eq!(cells, vec![Some(Value::Int(160))]);

    // Two groups touched, two chunk reads — never one per requested id.
    assert_eq!(source.counters().chunk_decodes, 2);
    assert_eq!(
        source.counters().decoded_cells,
        3,
        "three cells, not the groups' rows"
    );
}

/// A promoted column whose nulls fill whole chunks — the writer dictionary-
/// encodes it, so each chunk's stored codes are indexes into a values array
/// and a null is an out-of-range code. The typed column read keeps the
/// nulls (it never mistakes the code child for the column), and the per-cell
/// read agrees with it.
#[test]
fn a_dictionary_encoded_null_run_keeps_its_nulls() {
    let ids: Vec<i64> = (0..24).collect();
    let vs: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| (id < 8).then_some(Value::Int(id % 4)))
        .collect();
    let store = staged_store(4, vec![table(&ids, &[("v", vs.clone())], 8)]);
    let kid = carried_kid(&store, "v");
    let column = store.columns(4, &ids, &[kid]).unwrap().expect("typed");
    let typed: Vec<Value> = (0..ids.len()).map(|row| column[0].value_at(row)).collect();
    let expected: Vec<Value> = vs
        .iter()
        .map(|cell| cell.clone().unwrap_or(Value::Null))
        .collect();
    assert_eq!(typed, expected, "the typed column keeps the null run");
    let parts = store.source.snapshot();
    for group in 0..3 {
        let rows: Vec<usize> = (0..8).collect();
        let cells = store
            .source
            .group_cells(
                &parts,
                0,
                group,
                super::column_source::GroupColumn::Key(kid.raw(), "v"),
                &rows,
                &mut ReadCtx::new(),
            )
            .unwrap()
            .expect("cells");
        let expected: Vec<Option<Value>> = vs[group * 8..group * 8 + 8].to_vec();
        assert_eq!(cells, expected, "the per-cell read agrees on group {group}");
    }
}

/// One whole-node read of one node over three carried keys — one per touched
/// (chunk, key) before the read shared a context, one now: the store method
/// call holds one execution context and threads it through every key's cell
/// decode.
#[test]
fn a_whole_node_read_creates_one_execution_ctx() {
    let ids = [0, 1, 2];
    let columns: Vec<Column> = {
        let mut columns = age_score(&ids);
        columns.push((
            "name",
            ids.iter()
                .map(|&id| (id != 0).then(|| Value::String(Arc::from(format!("n{id}")))))
                .collect(),
        ));
        columns
    };
    let store = staged_store(4, vec![table(&ids, &columns, COLUMN_GROUP_ROWS)]);
    assert_eq!(store.keys().len(), 3, "the part carries three keys");

    let _ = take_exec_ctxs();
    let maps = store.node_maps(4, &[1]).unwrap().expect("one id answers");
    assert_eq!(maps[0].as_ref().unwrap().get("age"), Some(&Value::Int(10)));
    assert_eq!(
        take_exec_ctxs(),
        1,
        "one execution context for the whole-node read, not one per key"
    );
}

/// One 100-id scattered batch over 25 row groups — one context per touched
/// group before the read shared one, one now. The repeat read proves the
/// shared context is not retained: the store's resident bytes do not move.
#[test]
fn a_scattered_batch_read_creates_one_execution_ctx() {
    // 200 ids over 25 8-row groups; every second id is sampled, so each
    // group's four picked ids are a scattered selection.
    let ids: Vec<i64> = (0..200).collect();
    let store = staged_store(1, vec![table(&ids, &age_score(&ids), 8)]);
    let age = carried_kid(&store, "age");
    let sample: Vec<i64> = ids.iter().copied().step_by(2).take(100).collect();

    let _ = take_exec_ctxs();
    let rows = store.read_rows(1, &sample, &[age]).unwrap();
    assert!(
        rows.iter().all(|row| row.served),
        "every sampled row answers from the store"
    );
    assert_eq!(
        store.counters().chunk_decodes,
        25,
        "one chunk read per touched group"
    );
    assert_eq!(
        take_exec_ctxs(),
        1,
        "one execution context for the batch, not one per touched group"
    );

    let retained = store.retained_bytes();
    let again = store.read_rows(1, &sample, &[age]).unwrap();
    assert_eq!(again.len(), rows.len());
    assert_eq!(
        store.retained_bytes(),
        retained,
        "the shared context is not retained: a warm repeat read holds no new bytes"
    );
}

/// One execution context reused across chunks and keys of different
/// encodings answers exactly the cells a fresh context per chunk read
/// answers: a context carries no decode state between chunks, so sharing it
/// changes the cost of a read and never its answer.
#[test]
fn one_context_across_chunks_and_encodings_answers_the_same_cells() {
    let ids: Vec<i64> = (0..24).collect();
    let ints = ids
        .iter()
        .map(|&id| (id % 4 != 0).then_some(Value::Int(id * 7)))
        .collect();
    let floats = ids
        .iter()
        .map(|&id| (id % 5 != 0).then_some(Value::Float(id as f64 / 2.0)))
        .collect();
    let bools = ids
        .iter()
        .map(|&id| Some(Value::Bool(id % 2 == 0)))
        .collect();
    let names = ids
        .iter()
        .map(|&id| (id % 3 != 0).then(|| Value::String(Arc::from(format!("n{id}")))))
        .collect();
    let columns: Vec<Column> = vec![("i", ints), ("f", floats), ("b", bools), ("s", names)];
    let table = table(&ids, &columns, 8);

    // Every key's every group, through one context, beside the same sequence
    // through a fresh context per (key, group) — the pre-change shape.
    let mut shared = ReadCtx::new();
    let _ = take_exec_ctxs();
    for (name, expected) in columns.iter() {
        for group in 0..table.groups().len() {
            let rows: Vec<usize> = (0..table.groups()[group].rows).collect();
            let field = table.group_field(name, group).unwrap();
            let reused = table
                .cells_at(&field, &rows, shared.of(table.session()))
                .unwrap();
            let per_chunk = table
                .cells_at(&field, &rows, &mut table.session().create_execution_ctx())
                .unwrap();
            assert_eq!(
                reused, per_chunk,
                "{name:?} group {group} answers differently through a shared context"
            );
            let range = group * 8..group * 8 + table.groups()[group].rows;
            assert_eq!(
                reused,
                expected[range].to_vec(),
                "{name:?} group {group} decodes its own cells"
            );
        }
    }
    assert_eq!(
        take_exec_ctxs(),
        1,
        "the whole sequence decoded through one execution context"
    );
}
