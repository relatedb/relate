//! id()/elementId() equality seek tests (ADR-0155/LABS-157 hot path):
//! `id(x) = <expr>` / `id(x) IN <list>` (and the elementId spelling)
//! answer from the id-keyed storage instead of scanning every node.
//! Split from `pushdown_tests.rs` when that file grew past the 1k-line
//! review threshold; the string/property seek tests stayed there.

use super::test_support::{exec_cypher, node_id, profiled};
use super::*;
use crate::graph::Graph;
use relate_core::NodeId;

/// `id(x) = <expr>` and `id(x) IN <list>` answer from the id-keyed storage
/// instead of scanning every node (the pull/import hot path: one lookup per
/// relationship endpoint).
#[test]
fn id_equality_seeks_instead_of_scanning() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    let b = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    let c = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    g.commit_write();

    // Equality against a literal.
    let rows = exec_cypher(&g, &format!("MATCH (n) WHERE id(n) = {b} RETURN n")).rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(node_id(&rows[0][0]), b);

    // IN over a list of ids.
    let rows = exec_cypher(&g, &format!("MATCH (n) WHERE id(n) IN [{a}, {c}] RETURN n")).rows;
    assert_eq!(rows.len(), 2, "IN seek: {rows:?}");
    let mut ids: Vec<NodeId> = rows.iter().map(|r| node_id(&r[0])).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![a.min(c), a.max(c)]);

    // A duplicate list value stays one row: IN is set membership, the
    // seek dedups (a duplicate candidate row would be a regression).
    let rows = exec_cypher(&g, &format!("MATCH (n) WHERE id(n) IN [{a}, {a}] RETURN n")).rows;
    assert_eq!(rows.len(), 1, "duplicate IN value: {rows:?}");

    // A non-existent id yields no rows (not an error, not a scan hit).
    let rows = exec_cypher(&g, "MATCH (n) WHERE id(n) = 999999 RETURN n").rows;
    assert!(rows.is_empty());
}

/// The seek must not change semantics: a label on the pattern still filters
/// the seeked candidate.
#[test]
fn id_seek_keeps_pattern_semantics() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let b = g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
    g.commit_write();

    // The label filter still applies to the seeked candidate.
    let rows = exec_cypher(&g, &format!("MATCH (n:B) WHERE id(n) = {a} RETURN n")).rows;
    assert!(rows.is_empty(), "label must filter the seeked id: {rows:?}");
    let rows = exec_cypher(&g, &format!("MATCH (n:B) WHERE id(n) = {b} RETURN n")).rows;
    assert_eq!(rows.len(), 1);

    // A seeked id that was deleted between writes yields no rows.
    g.begin_write().unwrap();
    g.delete_node(a, true).unwrap();
    g.commit_write();
    let rows = exec_cypher(&g, &format!("MATCH (n) WHERE id(n) = {a} RETURN n")).rows;
    assert!(rows.is_empty(), "deleted id must not be returned: {rows:?}");
}

/// `elementId(x) = <string>` / `IN <list>` seeks too (the spelling generated
/// code and `relate pull` use; `id()` is deprecated in Neo4j Cypher).
#[test]
fn element_id_equality_seeks_instead_of_scanning() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    let b = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    g.commit_write();

    let rows = exec_cypher(
        &g,
        &format!("MATCH (n) WHERE elementId(n) = '4:rl-id:n{b}' RETURN n"),
    )
    .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(node_id(&rows[0][0]), b);

    let rows = exec_cypher(
        &g,
        &format!("MATCH (n) WHERE elementId(n) IN ['4:rl-id:n{a}', '4:rl-id:n{b}'] RETURN n"),
    )
    .rows;
    assert_eq!(rows.len(), 2);

    // A relationship element id never matches a node, and a foreign
    // namespace is not this engine's id space: no rows, no error.
    for bad in ["5:rl-id:r0", "4:neo4j:n0", "garbage"] {
        let rows = exec_cypher(
            &g,
            &format!("MATCH (n) WHERE elementId(n) = '{bad}' RETURN n"),
        )
        .rows;
        assert!(rows.is_empty(), "{bad} must not match: {rows:?}");
    }
}

/// A null member of an `id()`/`elementId()` `IN` list can never equal a
/// node's id, so it is dropped while the seek's candidate set is built: the
/// direct seek still fires instead of scanning the label (a list assembled
/// from optional matches keeps its lookup). A null-only list seeks nothing,
/// and a non-null unreadable member still declines to the scan. The
/// residual re-evaluates the predicate, so every answer is unchanged.
#[test]
fn null_in_list_members_keep_the_id_seek() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    let _b = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    let _c = g.create_node(vec!["N".into()], BTreeMap::new()).unwrap();
    g.commit_write();

    let node_reads = |cypher: &str| -> u64 {
        profiled(&g, cypher)
            .iter()
            .map(|record| record.reads.node_reads)
            .sum()
    };
    let id = |n| format!("4:rl-id:n{n}");
    let ids = |xs: &[String]| format!("MATCH (n) WHERE id(n) IN [{}] RETURN n", xs.join(","));
    let elems = |xs: &[String]| {
        format!(
            "MATCH (n) WHERE elementId(n) IN [{}] RETURN n",
            xs.join(",")
        )
    };

    // The plain list is the seek baseline: it reads only the named node,
    // never the whole label.
    let plain = ids(&[a.to_string()]);
    let seek_reads = node_reads(&plain);
    assert_eq!(seek_reads, 1, "a plain id list seeks: {seek_reads} reads");

    // A null in either position, and duplicates beside it, keep that seek:
    // same reads, same one row.
    for list in [
        vec![a.to_string(), "null".to_string()],
        vec!["null".to_string(), a.to_string()],
        vec![a.to_string(), a.to_string(), "null".to_string()],
    ] {
        let q = ids(&list);
        let rows = exec_cypher(&g, &q).rows;
        assert_eq!(rows.len(), 1, "{q}: {rows:?}");
        assert_eq!(node_id(&rows[0][0]), a, "{q}");
        assert_eq!(node_reads(&q), seek_reads, "{q}: seek must still fire");
    }

    // Null-only: a positive seek with an empty answer, no label read.
    let null_only = ids(&["null".to_string()]);
    assert!(exec_cypher(&g, &null_only).rows.is_empty(), "{null_only}");
    assert_eq!(node_reads(&null_only), 0, "{null_only} must not scan");

    // A non-null unreadable member still declines: the fractional control
    // scans every node of the pattern's population (the residual keeps the
    // one row the readable member names).
    let fractional = ids(&[a.to_string(), "1.25".to_string()]);
    let rows = exec_cypher(&g, &fractional).rows;
    assert_eq!(rows.len(), 1, "{fractional}: {rows:?}");
    assert!(
        node_reads(&fractional) > seek_reads,
        "{fractional}: an unreadable non-null member must still decline the seek"
    );

    // The elementId spelling takes the same rule.
    let plain_elems = elems(&[format!("'{}'", id(a))]);
    let elem_seek_reads = node_reads(&plain_elems);
    let elem_mixed = elems(&[format!("'{}'", id(a)), "null".to_string()]);
    let rows = exec_cypher(&g, &elem_mixed).rows;
    assert_eq!(rows.len(), 1, "{elem_mixed}: {rows:?}");
    assert_eq!(node_id(&rows[0][0]), a, "{elem_mixed}");
    assert_eq!(
        node_reads(&elem_mixed),
        elem_seek_reads,
        "{elem_mixed}: seek must still fire"
    );
    let elem_null_only = elems(&["null".to_string()]);
    assert!(
        exec_cypher(&g, &elem_null_only).rows.is_empty(),
        "{elem_null_only}"
    );
    assert_eq!(
        node_reads(&elem_null_only),
        0,
        "{elem_null_only} must not scan"
    );
}
