//! ADR-0734's point-read item: a promoted point read decodes the addressed
//! row alone — no full-group value-column decode — and locates the row from
//! the group's cached id list; and the statement view's `(id, key)` memo is
//! bounded, charged to the memory counter and drained when the view drops.

use std::collections::BTreeMap;

use relate_core::Value;

use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::super::test_table::{bools, ints, store_on, strings, table};
use super::point_read::{take_point_decodes, PointDecodes};
use super::take_group_id_decodes;
use crate::graph::prop_read::POINT_MEMO_BUDGET;

/// The three keys the multi-key fixture promotes, beside the residual
/// `other` key.
const PROMOTED: [&str; 3] = ["age", "name", "ok"];

/// One promoted `Int` key `k` and the residual `other` key.
fn one_key(rows: i64, group_rows: usize) -> Graph {
    let props = |i: i64| {
        BTreeMap::from([
            ("other".to_string(), Value::Int(i * 7)),
            ("k".to_string(), Value::Int(i % 16)),
        ])
    };
    let cells: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    store_on(rows, group_rows, props, vec![("k", ints(cells))], true)
}

/// Three promoted keys of three types — the materialization paths' K.
fn three_keys(rows: i64, group_rows: usize) -> Graph {
    let props = |i: i64| {
        BTreeMap::from([
            ("other".to_string(), Value::Int(i * 7)),
            ("age".to_string(), Value::Int(40 + i)),
            ("name".to_string(), Value::String(format!("n{i}").into())),
            ("ok".to_string(), Value::Bool(i % 2 == 0)),
        ])
    };
    let ages: Vec<Option<i64>> = (0..rows).map(|i| Some(40 + i)).collect();
    let names: Vec<Option<String>> = (0..rows).map(|i| Some(format!("n{i}"))).collect();
    let oks: Vec<Option<bool>> = (0..rows).map(|i| Some(i % 2 == 0)).collect();
    store_on(
        rows,
        group_rows,
        props,
        vec![
            ("age", ints(ages)),
            ("name", strings(names)),
            ("ok", bools(oks)),
        ],
        true,
    )
}

/// One point read's shape: no full-group value-column decode, one
/// addressed-row decode, one locate, one promoted-column scan.
const ONE_ROW: PointDecodes = PointDecodes {
    group: 0,
    row: 1,
    locates: 1,
    scans: 1,
};

/// One single-key point read decodes only the addressed row through a
/// row-range read and locates it from the group's id range — a dense group
/// answers the row as an offset, so the fixed id-list decode a fresh
/// statement used to pay is gone; a second id of the same group reuses the
/// same range.
#[test]
fn point_read_decodes_the_addressed_row_and_no_group() {
    let g = one_key(1024, 256);
    let ts = g.commit_ts();

    let _ = take_point_decodes();
    let _ = take_group_id_decodes();
    assert_eq!(
        g.node_prop_at(300, ts, "k").unwrap(),
        Some(Value::Int(300 % 16))
    );
    assert_eq!(
        take_point_decodes(),
        ONE_ROW,
        "a single-key point read performs zero full-group value-column decodes"
    );
    assert_eq!(
        take_group_id_decodes(),
        0,
        "a dense group locates the row from its id range, never an id-list decode"
    );

    let _ = take_point_decodes();
    let _ = take_group_id_decodes();
    assert_eq!(
        g.node_prop_at(301, ts, "k").unwrap(),
        Some(Value::Int(301 % 16))
    );
    assert_eq!(
        take_point_decodes(),
        ONE_ROW,
        "a second id of the same group decodes only its own row"
    );
    assert_eq!(
        take_group_id_decodes(),
        0,
        "the id range locates the second row"
    );
}

/// A gapped group still locates its row: its ids span more positions than
/// rows, so the point read decodes the group's id list once and binary
/// searches it — a second id of that group reuses the cached list, and an id
/// in a lane gap answers None.
#[test]
fn point_read_over_a_gapped_group_decodes_the_id_list_once() {
    let cells: Vec<Option<i64>> = [2, 3, 7, 8, 20, 21, 40, 100]
        .into_iter()
        .map(|id| Some(id * 10))
        .collect();
    let source = super::ColumnSource::new(
        vec![table(
            &[2, 3, 7, 8, 20, 21, 40, 100],
            vec![("k", ints(cells))],
            4,
        )],
        1 << 20,
        0,
    );

    let _ = take_group_id_decodes();
    assert_eq!(source.point(8, "k").unwrap(), Some(Value::Int(80)));
    assert_eq!(
        take_group_id_decodes(),
        1,
        "a gapped group's locate decodes its id list once"
    );
    assert_eq!(source.point(7, "k").unwrap(), Some(Value::Int(70)));
    assert_eq!(
        take_group_id_decodes(),
        0,
        "the cached id list locates the second id of the gapped group"
    );
    assert_eq!(
        source.point(5, "k").unwrap(),
        None,
        "an id in the group's lane gap is absent"
    );
}

/// The materialization paths read every promoted key through the one batch
/// path: one locate and one scan per row whatever K is, never a full-group
/// decode and never one scan per key, and the key set carries what the base
/// holds.
#[test]
fn k_key_materialization_reads_every_promoted_key() {
    let g = three_keys(8, 4);
    let ts = g.commit_ts();
    let id = 5;

    let _ = take_point_decodes();
    let node = g.node_at(id, ts).unwrap().expect("a visible node");
    for key in PROMOTED {
        assert!(node.properties.contains_key(key), "node carries {key}");
    }
    assert_eq!(
        take_point_decodes(),
        PointDecodes {
            group: 0,
            row: 0,
            locates: 1,
            scans: 1,
        },
        "a K-key whole-node read locates the row once and scans one group, not K"
    );

    g.begin_write().unwrap();
    let _ = take_point_decodes();
    g.cow_node(id).unwrap().expect("a live row");
    assert_eq!(
        take_point_decodes(),
        PointDecodes {
            group: 0,
            row: 0,
            locates: 1,
            scans: 1,
        },
        "merge_promoted_live takes the same one-locate, one-scan batch path"
    );
    g.abort_write().unwrap();

    let _ = take_point_decodes();
    let keys = g.node_prop_keys_at(id, ts).unwrap();
    for key in PROMOTED {
        assert!(
            keys.iter().any(|present| present == key),
            "key set has {key}"
        );
    }
    assert_eq!(
        take_point_decodes(),
        PointDecodes {
            group: 0,
            row: 0,
            locates: 1,
            scans: 1,
        },
        "push_promoted_keys takes the same one-locate, one-scan batch path"
    );
}

/// The statement view's memo turns a repeated `(id, key)` read into a map
/// hit (the decode counter does not move), is charged to the memory counter
/// and drained when the view drops, and stops growing at its budget.
#[test]
fn point_read_memo_is_bounded_charged_and_dropped_with_the_view() {
    let g = one_key(2048, 2048);
    let used = g.used_bytes();

    let view = ExecGraph::read(&g);
    let _ = take_point_decodes();
    assert_eq!(view.node_prop(7, "k").unwrap(), Some(Value::Int(7)));
    assert_eq!(take_point_decodes(), ONE_ROW);
    let _ = take_point_decodes();
    assert_eq!(view.node_prop(7, "k").unwrap(), Some(Value::Int(7)));
    assert_eq!(
        take_point_decodes(),
        PointDecodes {
            group: 0,
            row: 0,
            locates: 0,
            scans: 0,
        },
        "a repeated read of the same (id, key) leaves the decode counter unchanged"
    );

    let before = view.promoted_memo_bytes();
    assert!(before > 0, "the read populated the memo");
    assert!(
        g.used_bytes() >= used + before,
        "the memo's bytes are charged to the memory counter beside the source's decoded caches"
    );

    // Bounded: past its budget the memo stops growing, never passes it.
    for id in 9..2048 {
        let _ = view.node_prop(id, "k").unwrap();
    }
    assert!(
        view.promoted_memo_bytes() <= POINT_MEMO_BUDGET,
        "the memo stays inside its byte budget"
    );
    assert!(
        view.promoted_memo_bytes() > POINT_MEMO_BUDGET / 2,
        "the budget is what bound the memo, not the row count"
    );

    // Dropped with the view, its charge released with it.
    let memo = view.promoted_memo_bytes();
    let charged = g.used_bytes();
    drop(view);
    assert_eq!(
        g.used_bytes(),
        charged - memo,
        "the view's drop released exactly the memo's charge"
    );
}
