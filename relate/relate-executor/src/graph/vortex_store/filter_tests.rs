//! The store's pushed-predicate tests (ADR-0726, ADR-1065): the compiled
//! program over the encoded group columns, its zone-map pruning and settled
//! conjuncts, the pushed `count(*)` fold, and the physical / interpreter
//! paths that reach them. A sibling of [`super::tests`], which owns the
//! row-group read helpers these build on.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Node, PropertyMap, Value};
use relate_ir::{BinaryOp, Expr};
use relate_names::{NamedToken, SmallName, Token};

use super::tests::{batch, carried_kid, staged_store, table};
use crate::eval::bytecode::{NodeBytecode, SelectionMask};
use crate::exec::{execute_read_at, ExecRequest, ReadAdmission};
use crate::graph::{FoldRequest, PropStore, PushedOperand};
use crate::physical::try_compile_physical;

/// A plan-unresolved property key token.
fn named_tok(key: &str) -> NamedToken<relate_names::PropKeyId> {
    (SmallName::from(key), Token::Unresolved)
}

/// One compiled single-key comparison over `key`.
fn cmp_code(key: &str, op: BinaryOp, bound: Expr) -> NodeBytecode {
    NodeBytecode::from_cmp(named_tok(key), op, &bound).expect("the comparison compiles")
}

/// The pushed predicate evaluates over the **encoded** group columns through
/// the Vortex compare kernels, and the zone map prunes a row group the
/// comparison cannot match before its column is ever read.
#[test]
fn the_filter_prunes_a_group_from_its_zone_before_decoding() {
    // 24 ids over three 8-row groups; `age` = 10 * id is Int, whose zone
    // bounds the writer proves exact.
    let ids: Vec<i64> = (0..24).collect();
    let ages: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let store = staged_store(4, vec![table(&ids, &[("age", ages)], 8)]);

    // `age < 80` can hold only inside the first group (0..=70): every later
    // group's minimum is 80.
    let code = cmp_code("age", BinaryOp::Lt, Expr::Int(80));
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(store
        .filter(4, &ids, &code, &[Value::Int(80)], &mut mask)
        .unwrap());
    assert_eq!(
        store.source.decodes(),
        0,
        "no group column is decoded: the encoded compare answers the mixed group"
    );
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "one compare kernel ran, on the one unpruned group"
    );
    for (i, &id) in ids.iter().enumerate() {
        assert_eq!(mask.is_set(i), id < 8, "id {id} answered at index {i}");
    }

    // A bound below every group's minimum prunes them all: no column decodes.
    let none = cmp_code("age", BinaryOp::Lt, Expr::Int(0));
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(store
        .filter(4, &ids, &none, &[Value::Int(0)], &mut mask)
        .unwrap());
    assert_eq!(
        store.source.decodes(),
        0,
        "a fully pruned batch decodes nothing"
    );
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "a fully pruned batch runs no compare kernel"
    );
    assert_eq!(mask.count_ones(ids.len()), 0);

    // A bound inside the first group's range keeps that group and clears the
    // rows that fail; the group's column is still the cached decode.
    let some = cmp_code("age", BinaryOp::Lt, Expr::Int(25));
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(store
        .filter(4, &ids, &some, &[Value::Int(25)], &mut mask)
        .unwrap());
    let kept: Vec<i64> = ids
        .iter()
        .enumerate()
        .filter(|(i, _)| mask.is_set(*i))
        .map(|(_, &id)| id)
        .collect();
    assert_eq!(kept, vec![0, 1, 2], "only the rows below 25 survive");
    assert_eq!(store.source.decodes(), 0, "the warm group decodes nothing");
    assert_eq!(
        store.source.encoded_compares(),
        2,
        "the second group's compare"
    );

    // A fresh store per answer kind, so the decode counts are the verdicts'
    // own. `IS NOT NULL` holds for every row of every group: no decode.
    let ages =
        || -> Vec<Option<Value>> { ids.iter().map(|&id| Some(Value::Int(id * 10))).collect() };
    let not_null = NodeBytecode::from_null(named_tok("age"), false).unwrap();
    let all = staged_store(4, vec![table(&ids, &[("age", ages())], 8)]);
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(all.filter(4, &ids, &not_null, &[], &mut mask).unwrap());
    assert_eq!(
        all.source.decodes(),
        0,
        "an all-matching batch decodes nothing"
    );
    assert_eq!(mask.count_ones(ids.len()), ids.len());

    // `NOT (age = 30)` holds for every row outside the group holding 30, so
    // only that group decodes.
    let not_thirty = NodeBytecode::compile_entries_and_exprs_in_scope(
        Some(&SmallName::from("n")),
        std::iter::empty(),
        std::slice::from_ref(&relate_ir::Expr::Unary {
            op: relate_ir::UnaryOp::Not,
            expr: Box::new(Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(Expr::Property {
                    expr: Box::new(relate_ir::Expr::Variable("n".into())),
                    key: "age".into(),
                    key_id: Token::Unresolved,
                }),
                right: Box::new(Expr::Int(30)),
            }),
        }),
        crate::eval::ValueScope::none(),
    )
    .unwrap();
    let mixed = staged_store(4, vec![table(&ids, &[("age", ages())], 8)]);
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(mixed
        .filter(4, &ids, &not_thirty, &[Value::Int(30)], &mut mask)
        .unwrap());
    assert_eq!(
        mixed.source.decodes(),
        0,
        "only the group whose zone holds 30 is evaluated, over its encoded column"
    );
    assert_eq!(mixed.source.encoded_compares(), 1);
    let kept: Vec<i64> = ids
        .iter()
        .enumerate()
        .filter(|(i, _)| mask.is_set(*i))
        .map(|(_, &id)| id)
        .collect();
    assert_eq!(
        kept,
        (0..24).filter(|&id| id != 3).collect::<Vec<i64>>(),
        "only the row equal to 30 fails"
    );

    // A delta row lives in the overlay, not the columns: the batch declines.
    store.on_publication(
        5,
        &[crate::graph::PublishedRow {
            id: 1,
            labels: Vec::new(),
            props: Vec::new(),
            deleted: false,
        }],
    );
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(!store
        .filter(5, &ids, &code, &[Value::Int(80)], &mut mask)
        .unwrap());
}

/// One staged store-on graph and its store-off oracle over `ages`: the part
/// sealed and the compact records residual, and the same rows as compact
/// records only.
fn staged_and_residual(
    ids: &[i64],
    ages: Vec<Option<Value>>,
) -> (crate::graph::Graph, crate::graph::Graph) {
    let nodes: Vec<Node> = ids
        .iter()
        .map(|&id| {
            Node::new(
                id,
                Arc::new(vec!["N".to_string()]),
                PropertyMap::share(BTreeMap::from([("age".to_string(), Value::Int(id * 10))])),
            )
        })
        .collect();
    let on = crate::graph::Graph::default();
    on.set_commit_ts(1);
    let mut batches = std::iter::once(Ok(batch(ids, &[("age", ages)])));
    on.stage_node_part(&mut batches).unwrap();
    on.load_checkpoint_nodes_residual(&nodes, &["age".to_string()])
        .unwrap();
    on.finish_restore();
    on.rebuild_indexes();

    let off = crate::graph::Graph::default();
    off.set_commit_ts(1);
    off.load_checkpoint_nodes_residual(&nodes, &[]).unwrap();
    off.finish_restore();
    off.rebuild_indexes();
    assert_eq!(off.vortex_parts(), 0, "the oracle has no store");
    (on, off)
}

/// Run one read statement over `graph`: whether it compiles to the physical
/// plan or runs the interpreter, the answer rows and the store's (decoded
/// group columns, encoded compare kernels).
fn run_read(
    graph: &crate::graph::Graph,
    statement: &str,
    physical: bool,
) -> (Vec<Vec<Value>>, usize, usize) {
    let schema = graph.schema_snapshot();
    let query = relate_front::parse_and_lower(statement).expect("parse and lower");
    let plan = relate_planner::plan(query, &mut |_| false).expect("plan");
    let compiled = physical.then(|| {
        try_compile_physical(&plan, graph, &schema)
            .expect("the statement lowers to the physical plan")
    });
    let pin = graph.pin_now().unwrap();
    let params = BTreeMap::new();
    let admission = ReadAdmission {
        graph,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &plan,
            params: &params,
            query_text: statement,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            physical: compiled.as_ref(),
            tx_registry: None,
            query_progress: None,
        },
        cancel: None,
        ontology_document: None,
    };
    let rows = execute_read_at(&admission).expect("the read runs").rows;
    let decodes = graph.vortex.get().map_or(0, |store| store.source.decodes());
    let compares = graph
        .vortex
        .get()
        .map_or(0, |store| store.source.encoded_compares());
    (rows, decodes, compares)
}

/// One physical-engine scan with a pushed predicate reaches the store's
/// `PropStore::filter` and its zone maps prune every row group before a
/// decode; the store-off physical scan answers the same rows. The ids
/// projection is what the physical `Filter` answers here; the pushed count's
/// own path is the sibling test
/// [`a_physical_count_folds_under_a_pushed_predicate_without_a_cell`].
#[test]
fn a_physical_scan_filters_through_the_store_and_decodes_no_pruned_group() {
    // Three full 8192-row groups: `age` rises with the id, so a bound
    // inside the first group prunes the other two whole.
    let ids: Vec<i64> = (0..24_576).collect();
    let ages: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let (on, off) = staged_and_residual(&ids, ages);

    const QUERY: &str = "MATCH (n:N) WHERE n.age < 1000 RETURN id(n) AS id";
    let (on_rows, on_decodes, on_compares) = run_read(&on, QUERY, true);
    let (off_rows, off_decodes, off_compares) = run_read(&off, QUERY, true);
    assert_eq!(
        on_rows,
        (0..100).map(|id| vec![Value::Int(id)]).collect::<Vec<_>>(),
        "the physical scan answers the ids below 100: got {} rows (decodes {on_decodes})",
        on_rows.len()
    );
    assert_eq!(on_rows, off_rows, "store-on diverged from store-off");
    assert_eq!(
        on_decodes, 0,
        "the store's filter decoded no group: the unpruned group answered encoded"
    );
    assert_eq!(off_decodes, 0, "the store-off scan decodes nothing");
    assert!(
        on_compares > 0,
        "the physical path's filter ran the encoded compare kernel"
    );
    assert_eq!(off_compares, 0, "the store-off scan runs no kernel");
    // Three row groups hold the full range: the bound 1000 prunes the two
    // groups whose minimum is above it, and the physical statement's filter
    // is where that pruning happened.
    // The scan answers each 1024-row batch against the group holding it, so
    // the two pruned groups contribute one verdict per batch they hold: the
    // sixteen batches of groups 1 and 2 never reach a decode.
    let pruned = on
        .vortex
        .get()
        .map_or(0, |store| store.source.zone_pruned());
    assert_eq!(pruned, 16, "two of the three row groups were zone-pruned");
}

/// `MATCH (n:N) WHERE n.age < 1000 RETURN count(n)` on the physical engine
/// folds each scan chunk through the store's pushed predicate (the count
/// operator's `PropStore::fold`): the predicate's mixed group answers from its
/// encoded mask and the two groups above the bound are pruned whole, so the
/// statement builds no property value (zero `Column::value_at` calls), reads no
/// point cell and decodes no group — and the store-free interpreter, the route
/// a store-off statement keeps, answers the same row.
#[test]
fn a_physical_count_folds_under_a_pushed_predicate_without_a_cell() {
    let ids: Vec<i64> = (0..24_576).collect();
    let ages: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let (on, off) = staged_and_residual(&ids, ages);

    // The open's own reads are not this measurement's subject.
    let _ = crate::exec::chunk::take_value_at_calls();
    const QUERY: &str = "MATCH (n:N) WHERE n.age < 1000 RETURN count(n) AS c";
    let (on_rows, on_decodes, _) = run_read(&on, QUERY, true);
    let value_at = crate::exec::chunk::take_value_at_calls();
    // The store-free graph runs the interpreter's own count fold.
    let (off_rows, _, _) = run_read(&off, QUERY, false);

    assert_eq!(
        on_rows,
        vec![vec![Value::Int(100)]],
        "the count of the ids below 100 (decodes {on_decodes})"
    );
    assert_eq!(on_rows, off_rows, "store-on diverged from store-off");
    assert_eq!(on_decodes, 0, "no group column decoded");
    assert_eq!(
        value_at, 0,
        "no property value built: the fold answered every chunk from the store"
    );
    let store = on.vortex.get().expect("the store-on graph carries a store");
    let counters = store.counters();
    assert_eq!(counters.cursor_cells, 0, "no point read");
    assert_eq!(counters.decoded_cells, 0, "no typed single cell read");
    assert_eq!(
        store.source.zone_pruned(),
        16,
        "the two groups above the bound were pruned whole"
    );
}

/// The `=` seek over a carried column answers its ascending ids from the
/// zone map and the encoded compare kernel — a group the bounds rule out is
/// never read, a single-valued group answers without a kernel, and the
/// answer is capped at `cap + 1`. A value the kernel cannot order (a float
/// column) and a delta row decline to the index route.
#[test]
fn the_equality_seek_prunes_by_zone_and_answers_ascending_ids() {
    let ids: Vec<i64> = (0..24).collect();
    // `k` rises across the three groups; `grp` is single-valued per group.
    let keys: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let grps: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let store = staged_store(4, vec![table(&ids, &[("k", keys), ("grp", grps)], 8)]);
    let kid = |name: &str| carried_kid(&store, name);

    // Only the group holding 30 is read: the later groups' minimum is 80.
    let found = store
        .equality(kid("k"), &[Value::Int(30)], None)
        .unwrap()
        .expect("the seek answers a carried key");
    assert_eq!(found, vec![3], "the one matching row, ascending");
    assert_eq!(store.source.decodes(), 0, "no group column decoded");
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "one compare kernel ran, on the one unpruned group"
    );

    // A value no group holds prunes every group: no kernel, empty answer.
    let none = store
        .equality(kid("k"), &[Value::Int(9999)], None)
        .unwrap()
        .expect("the seek answers an absent value");
    assert!(none.is_empty());
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "a fully pruned seek runs no compare kernel"
    );

    // A single-valued group's zone settles the equality: every row of group
    // 1 answers without a kernel.
    let grp = store
        .equality(kid("grp"), &[Value::Int(1)], None)
        .unwrap()
        .expect("the seek answers a zone-settled value");
    assert_eq!(grp, (8..16).collect::<Vec<i64>>(), "all of group 1");
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "the settled group reads no column"
    );
    assert_eq!(store.source.decodes(), 0, "and decodes nothing");

    // The capped serve stops at `cap + 1`, the over-cap signal.
    let capped = store
        .equality(kid("grp"), &[Value::Int(1)], Some(2))
        .unwrap()
        .expect("the capped seek answers");
    assert_eq!(capped, vec![8, 9, 10], "cap + 1 ids, ascending");

    // A float column declines: the kernel cannot order it.
    let floats: Vec<Option<Value>> = (0..24).map(|id| Some(Value::Float(id as f64))).collect();
    let float_store = staged_store(4, vec![table(&ids, &[("f", floats)], 8)]);
    let float_kid = carried_kid(&float_store, "f");
    assert_eq!(
        float_store
            .equality(float_kid, &[Value::Float(2.0)], None)
            .unwrap(),
        None,
        "a float column declines to the index route"
    );

    // A delta row's committed state lives in the overlay, not the columns.
    store.on_publication(
        5,
        &[crate::graph::PublishedRow {
            id: 1,
            labels: Vec::new(),
            props: Vec::new(),
            deleted: false,
        }],
    );
    assert_eq!(
        store.equality(kid("k"), &[Value::Int(30)], None).unwrap(),
        None,
        "a delta declines the columnar seek"
    );
}

/// The executor's property-equality lookup takes the store arm for a carried
/// key: the answer is the store-off graph's, and the store answered it with
/// its compare kernel rather than a record read.
#[test]
fn the_equality_lookup_takes_the_store_arm_for_a_carried_key() {
    let ids: Vec<i64> = (0..24).collect();
    let ages: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let (on, off) = staged_and_residual(&ids, ages);

    let labels = vec!["N".to_string()];
    let props = BTreeMap::from([("age".to_string(), Value::Int(30))]);
    let on_ids = on
        .lookup_nodes_upto_at(&labels, &props, 1, None)
        .expect("the store-on lookup answers");
    let off_ids = off
        .lookup_nodes_upto_at(&labels, &props, 1, None)
        .expect("the store-off lookup answers");
    assert_eq!(on_ids, vec![3], "the one node whose age is 30");
    assert_eq!(on_ids, off_ids, "store-on diverged from store-off");
    let compares = on
        .vortex
        .get()
        .map_or(0, |store| store.source.encoded_compares());
    assert!(
        compares > 0,
        "the store's equality kernel answered the seek, not a record read"
    );
}

/// One compiled `a >= 40 AND b = 1` over two keys.
fn two_key_and_code(first: &str, second: &str) -> NodeBytecode {
    NodeBytecode::compile_entries_and_exprs_in_scope(
        Some(&SmallName::from("n")),
        std::iter::empty(),
        std::slice::from_ref(&relate_ir::Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(Expr::Binary {
                op: BinaryOp::Gte,
                left: Box::new(relate_ir::Expr::Property {
                    expr: Box::new(relate_ir::Expr::Variable("n".into())),
                    key: first.into(),
                    key_id: Token::Unresolved,
                }),
                right: Box::new(Expr::Int(40)),
            }),
            right: Box::new(Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(relate_ir::Expr::Property {
                    expr: Box::new(relate_ir::Expr::Variable("n".into())),
                    key: second.into(),
                    key_id: Token::Unresolved,
                }),
                right: Box::new(Expr::Int(1)),
            }),
        }),
        crate::eval::ValueScope::none(),
    )
    .unwrap()
}

/// A conjunct the row group's zone map settles is never decoded: the group's
/// `grp` column is single-valued there, so the `grp = 1` leaf answers from its
/// zone and only the unsettled `k >= 40` column is read — and read encoded.
#[test]
fn a_zone_settled_conjunct_is_not_decoded() {
    let ids: Vec<i64> = (0..24).collect();
    // `k` rises across the three groups; `grp` is the group index, so group
    // 1's zone proves `grp = 1` for every row and the others prove it for none.
    let keys: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let grps: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let store = staged_store(4, vec![table(&ids, &[("k", keys), ("grp", grps)], 8)]);

    let code = two_key_and_code("k", "grp");
    let consts = [Value::Int(40), Value::Int(1)];
    let mut mask = SelectionMask::all_set(ids.len());
    assert!(store.filter(4, &ids, &code, &consts, &mut mask).unwrap());
    let kept: Vec<i64> = ids
        .iter()
        .enumerate()
        .filter(|(i, _)| mask.is_set(*i))
        .map(|(_, &id)| id)
        .collect();
    assert_eq!(
        kept,
        (8..16).collect::<Vec<i64>>(),
        "all of group 1 is at or above 40"
    );
    assert_eq!(
        store.source.decodes(),
        0,
        "neither column is decoded: the zone settles one conjunct and the kernel reads the other encoded"
    );
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "one compare kernel ran, on the unsettled conjunct"
    );
    assert_eq!(
        store.source.settled_slots(),
        1,
        "exactly one key slot (grp) was settled by the zone map"
    );
}

/// `count(*)` under a pushed predicate answers each row group from its zone
/// map and the encoded mask's true count: no decoded column, no property
/// value constructed, no point read — and `filter` yields the same rows
/// through the same evaluator.
#[test]
fn the_count_fold_answers_a_predicate_without_materializing_a_row() {
    let ids: Vec<i64> = (0..24).collect();
    let keys: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 10))).collect();
    let grps: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id / 8))).collect();
    let store = staged_store(4, vec![table(&ids, &[("k", keys), ("grp", grps)], 8)]);

    let code = two_key_and_code("k", "grp");
    let consts = [Value::Int(40), Value::Int(1)];
    // `MATCH (n) WHERE n.k >= 40 AND n.grp = 1 RETURN count(n)`: groups 0 and 2
    // are zone-answered none, group 1 contributes its encoded mask's true count.
    let mut sink = crate::exec::TableStorage::Ungrouped(vec![crate::exec::AggAccum::CountStar(0)]);
    let aggs = [crate::graph::PushedAgg {
        kind: relate_ir::AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let mask = [u64::MAX];
    assert!(store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: Some((&code, &consts)),
                key: crate::graph::GroupKeySource::None,
                aggs: &aggs,
                residual_keys: None,
            },
            &mut sink,
        )
        .unwrap());
    let crate::exec::TableStorage::Ungrouped(seats) = &sink else {
        panic!("the fold's sink stays ungrouped")
    };
    assert_eq!(
        seats[0].count_value(),
        Some(8),
        "the eight rows of group 1, all at or above 40"
    );
    // No row was materialized: no group column decoded, no single cell read
    // (a point read builds the only property `Value`s this path could make),
    // while the encoded mask answered the mixed group.
    assert_eq!(store.source.decodes(), 0, "no group column decoded");
    let counters = store.counters();
    assert_eq!(counters.cursor_cells, 0, "no point read");
    assert_eq!(counters.decoded_cells, 0, "no typed single cell read");
    assert_eq!(
        store.source.encoded_compares(),
        1,
        "the mixed group answered through one encoded compare kernel"
    );
    assert_eq!(
        store.source.settled_slots(),
        1,
        "grp answered from its zone"
    );
    // The two groups holding no `grp = 1` row are pruned whole before any
    // decode: groups 0 and 2 fail on their `grp` zone, group 1 alone answers.
    assert_eq!(
        store.source.zone_pruned(),
        2,
        "the two non-matching row groups were pruned"
    );
    // The production PROFILE counters record the one answered fold and the
    // two pruned groups.
    let answered = store.pushdown_counters();
    assert_eq!(answered.fold_pushed, 1, "the fold answered one batch");
    assert_eq!(answered.filter_pushed, 0, "no pushed filter ran yet");
    assert_eq!(answered.zone_pruned, 2, "the pruned groups are counted");

    // `filter` returns the same rows through the same evaluator.
    let mut selection = SelectionMask::all_set(ids.len());
    assert!(store
        .filter(4, &ids, &code, &consts, &mut selection)
        .unwrap());
    assert_eq!(
        selection.count_ones(ids.len()),
        usize::try_from(seats[0].count_value().unwrap()).unwrap(),
        "filter and the count fold agree row for row"
    );

    // A predicate the kernels do not answer (a float column) declines to the
    // caller's decoded fold, and the count seat stays untouched.
    let floats: Vec<Option<Value>> = (0..24).map(|id| Some(Value::Float(id as f64))).collect();
    let float_store = staged_store(4, vec![table(&ids, &[("f", floats)], 8)]);
    let float_code = cmp_code("f", BinaryOp::Lt, Expr::Float(12.0));
    let mut float_sink =
        crate::exec::TableStorage::Ungrouped(vec![crate::exec::AggAccum::CountStar(0)]);
    assert!(!float_store
        .fold(
            FoldRequest {
                ts: 4,
                ids: &ids,
                mask: &mask,
                pred: Some((&float_code, &[Value::Float(12.0)])),
                key: crate::graph::GroupKeySource::None,
                aggs: &aggs,
                residual_keys: None,
            },
            &mut float_sink,
        )
        .unwrap());
    let crate::exec::TableStorage::Ungrouped(float_seats) = &float_sink else {
        panic!("the declined fold leaves its sink ungrouped")
    };
    assert_eq!(
        float_seats[0].count_value(),
        Some(0),
        "a decline lands nothing"
    );
}
