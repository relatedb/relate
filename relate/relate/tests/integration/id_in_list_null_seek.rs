//! #2222: a null member of an `id()`/`elementId()` `IN` list can never
//! equal a node's id, so it must not disable the direct id seek. The
//! issue's `WHERE id(n) IN [4095, 4095, null]` read the whole 4,096-node
//! label for one row, and `[null]` read all 4,096 to return none. The seek
//! set is now built from the non-null members (the residual still
//! re-evaluates the predicate, so answers never change), while a non-null
//! member the id conversion cannot read still declines to the label scan.
//!
//! The plan-shape probe is the store work: this store narrates the seek
//! and the scan under the same operator, so the serving candidate source
//! is visible only as the node reads the clause performed — the served
//! seek reads the named nodes, the declined form reads the whole label.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::{run, run_with_params, scalar};
use relate::Value;

/// Node count of the `:N` population; node `k` (created first → id 0)
/// carries `x = k + 1`, so id `4095` names the last node.
const NODES: i64 = 4096;
/// The label population's one id the queries look for, and its `x`.
const TARGET: i64 = 4095;
const TARGET_X: i64 = NODES;

fn store() -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        &format!("UNWIND range(1,{NODES}) AS i CREATE (:N {{x: i}})"),
    );
    assert_eq!(
        scalar(
            &mut c,
            &format!("MATCH (n:N) WHERE id(n) = {TARGET} RETURN n.x")
        ),
        Value::Int(TARGET_X),
        "fixture: node id {TARGET} is the last created node"
    );
    c
}

/// `(rows, node reads, db hits)` of a `PROFILE`d statement — the store
/// work summed over the plan's operators, the read that separates the id
/// seek from the label scan.
fn profiled(
    c: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, Value>,
) -> (Vec<Vec<Value>>, u64, u64) {
    let result = run_with_params(c, &format!("PROFILE {query}"), params);
    let tree = plan(&result);
    (
        result.rows.clone(),
        tree_metric(tree, |m| m.reads.node_reads),
        tree_metric(tree, |m| m.db_hits),
    )
}

/// The predicate over the last node, in the clause-`WHERE` spelling a
/// seeded statement takes, and the same statement forced onto the label
/// scan (`USING SCAN`) — the unseeded oracle whose answer and store work
/// every perturbation is compared against.
fn seeded(predicate: &str) -> String {
    format!("MATCH (n:N) WHERE {predicate} RETURN n.x")
}

fn scanned(predicate: &str) -> String {
    format!("MATCH (n:N) USING SCAN n:N WHERE {predicate} RETURN n.x")
}

/// Every null-carrying spelling of the issue's list keeps the direct id
/// seek: one node read for the one row, none for a null-only list — and
/// the answer and store work of the forced scan prove the seek read the
/// members the residual would have matched, no more.
#[test]
fn a_null_member_keeps_the_id_in_list_seek() {
    let mut c = store();
    let one = Value::Int(TARGET_X);

    // The base query and its perturbations: null after, before, alone,
    // beside a duplicate, and the elementId spelling — each returns the
    // one row (or none) after reading only the named nodes.
    for (predicate, want_rows) in [
        (
            format!("id(n) IN [{TARGET}, {TARGET}, null]"),
            vec![vec![one.clone()]],
        ),
        (
            format!("id(n) IN [{TARGET}, null]"),
            vec![vec![one.clone()]],
        ),
        (
            format!("id(n) IN [null, {TARGET}]"),
            vec![vec![one.clone()]],
        ),
        (
            format!("id(n) IN [{TARGET}, {TARGET}]"),
            vec![vec![one.clone()]],
        ),
        ("id(n) IN [null]".to_string(), Vec::new()),
        (
            format!("elementId(n) IN ['4:rl-id:n{TARGET}', null]"),
            vec![vec![one.clone()]],
        ),
        ("elementId(n) IN [null]".to_string(), Vec::new()),
    ] {
        let (rows, node_reads, db_hits) = profiled(&mut c, &seeded(&predicate), BTreeMap::new());
        assert_eq!(rows, want_rows, "{predicate}: rows changed");
        assert_eq!(
            node_reads,
            want_rows.len() as u64,
            "{predicate}: {node_reads} node reads (db_hits {db_hits}) — the seek declined"
        );
        assert_eq!(db_hits, node_reads, "{predicate}: db_hits {db_hits}");
    }

    // Differential: the same predicates under `USING SCAN` answer exactly
    // the same rows — and pay the whole label — so the seek only narrows.
    for predicate in [
        format!("id(n) IN [{TARGET}, {TARGET}, null]"),
        format!("id(n) IN [{TARGET}, null]"),
        format!("id(n) IN [null, {TARGET}]"),
        "id(n) IN [null]".to_string(),
        format!("elementId(n) IN ['4:rl-id:n{TARGET}', null]"),
    ] {
        let (seek_rows, _, _) = profiled(&mut c, &seeded(&predicate), BTreeMap::new());
        let (scan_rows, scan_reads, _) = profiled(&mut c, &scanned(&predicate), BTreeMap::new());
        assert_eq!(
            seek_rows, scan_rows,
            "{predicate}: seek answer must equal the scan's"
        );
        assert_eq!(
            scan_reads, NODES as u64,
            "{predicate}: the oracle must scan the label"
        );
    }

    // A non-null member the id conversion cannot read still declines: the
    // fractional control reads the whole label (the answer is unchanged).
    for predicate in [
        format!("id(n) IN [1.25, {TARGET}]"),
        format!("id(n) IN [1.25, {TARGET}, null]"),
    ] {
        let (rows, node_reads, _) = profiled(&mut c, &seeded(&predicate), BTreeMap::new());
        assert_eq!(rows, vec![vec![one.clone()]], "{predicate}: rows changed");
        assert_eq!(
            node_reads, NODES as u64,
            "{predicate}: an unreadable non-null member must still decline the seek"
        );
    }
}

/// The bare node-variable spelling (`n IN [u, null]`, LABS-250) is the
/// same seek tail: the row-bound anchor keeps its direct candidate and the
/// null adds nothing — the shape a list assembled from optional matches
/// produces. The unseeded `USING SCAN` oracle answers the same rows.
#[test]
fn a_null_beside_a_bound_node_keeps_the_node_list_seek() {
    let mut c = store();
    let anchor = format!("MATCH (u:N) WHERE id(u) = {TARGET} ");
    let seek = format!("{anchor}MATCH (n:N) WHERE n IN [u, null] RETURN n.x");
    let scan = format!("{anchor}MATCH (n:N) USING SCAN n:N WHERE n IN [u, null] RETURN n.x");

    // The anchor's own seek reads one node; the served node list adds the
    // one bound candidate. A declined list reads the whole label instead.
    let (rows, node_reads, _) = profiled(&mut c, &seek, BTreeMap::new());
    assert_eq!(rows, vec![vec![Value::Int(TARGET_X)]], "rows changed");
    assert_eq!(
        node_reads, 2,
        "{node_reads} node reads — the node list seek declined"
    );

    let (scan_rows, scan_reads, _) = profiled(&mut c, &scan, BTreeMap::new());
    assert_eq!(rows, scan_rows, "seek answer must equal the scan's");
    assert_eq!(
        scan_reads,
        NODES as u64 + 1,
        "the oracle must scan the label"
    );
}

/// The inline pattern-`WHERE` spelling and the parameterized list take the
/// same rule as the clause `WHERE`: a null member does not disable the
/// seek, and the answer matches the clause form.
#[test]
fn inline_and_parameter_lists_skip_the_null_the_same_way() {
    let mut c = store();
    let one = Value::Int(TARGET_X);

    let inline = format!("MATCH (n:N WHERE id(n) IN [{TARGET}, null]) RETURN n.x");
    let (rows, node_reads, _) = profiled(&mut c, &inline, BTreeMap::new());
    assert_eq!(rows, vec![vec![one.clone()]], "inline WHERE: rows changed");
    assert_eq!(
        node_reads, 1,
        "inline WHERE: {node_reads} node reads — the seek declined"
    );

    let mut params = BTreeMap::new();
    params.insert(
        "ids".to_string(),
        Value::List(vec![Value::Int(TARGET), Value::Null].into()),
    );
    let parameterized = "MATCH (n:N) WHERE id(n) IN $ids RETURN n.x";
    let (rows, node_reads, _) = profiled(&mut c, parameterized, params.clone());
    assert_eq!(rows, vec![vec![one.clone()]], "$ids: rows changed");
    assert_eq!(
        node_reads, 1,
        "$ids: {node_reads} node reads — the seek declined"
    );

    let (seek_rows, _, _) = profiled(&mut c, parameterized, params);
    let (scan_rows, scan_reads, _) = profiled(
        &mut c,
        "MATCH (n:N) USING SCAN n:N WHERE id(n) IN $ids RETURN n.x",
        BTreeMap::from([(
            "ids".to_string(),
            Value::List(vec![Value::Int(TARGET), Value::Null].into()),
        )]),
    );
    assert_eq!(
        seek_rows, scan_rows,
        "$ids: seek answer must equal the scan's"
    );
    assert_eq!(
        scan_reads, NODES as u64,
        "$ids: the oracle must scan the label"
    );
}
