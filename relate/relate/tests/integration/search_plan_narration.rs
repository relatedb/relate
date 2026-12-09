//! The `SEARCH`-driven plan start (#1136: EXPLAIN reports `AllNodesScan`
//! for a SEARCH whose plan starts from the index). A `SEARCH` bound to a
//! lone node supplies the node from its index, so the clause never reads
//! the node store: the label-less scan's `AllNodesScan` plan warning is a
//! false positive, labeled or not, vector or fulltext, literal or
//! parameter, with or without a `WHERE`. A genuine label-less scan keeps
//! the warning.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node_where, metrics, plan, served};
use common::rows::{has_notification, run, run_with_params};
use relate::Value;
use relate_model::wire::NotificationKind;

/// The store the search suites plan against: a fulltext and a vector index
/// on `:Person`, one matching person, and enough unindexed `:Other` nodes
/// that a node-store scan would show in the PROFILE read count.
fn search_store() -> relate::Connection {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE FULLTEXT INDEX names FOR (n:Person) ON EACH [n.name]",
    );
    run(
        &mut conn,
        "CREATE VECTOR INDEX embeds FOR (p:Person) ON p.embed",
    );
    run(&mut conn, "CALL db.awaitIndexes()");
    run(
        &mut conn,
        "UNWIND range(1, 500) AS i CREATE (:Other {i: i})",
    );
    run(
        &mut conn,
        "CREATE (:Person {name: 'Delta Norte', embed: [1.0, 0.0]})",
    );
    conn
}

/// Whether any plan node carries the `AllNodesScan` warning.
fn warns_all_nodes_scan(node: &relate::PlanNode) -> bool {
    find_node_where(node, |node| {
        node.warnings
            .iter()
            .any(|warning| matches!(warning, relate::PlanWarning::AllNodesScan))
    })
    .is_some()
}

/// The MATCH clause's operator — the node whose metrics name the traversal
/// rung (the walker the SEARCH MATCH always reports, LABS-1117).
fn match_operator(tree: &relate::PlanNode) -> &relate::PlanNode {
    served(tree).expect("the MATCH operator ran")
}

/// A SEARCH-driven statement plans and profiles without the `AllNodesScan`
/// warning: the index seeds the start, so the label-less node shape never
/// scans the node store. The labeled form agrees (it never warned), and
/// PROFILE's one store read proves both start from the index rather than
/// the 501-node store. `params` binds a `$param` spelling; the empty map is
/// the literal form, so every spelling gets the same assertion set.
fn assert_search_drives_the_start(
    conn: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, Value>,
) {
    let explained = run_with_params(conn, &format!("EXPLAIN {query}"), params.clone());
    let tree = plan(&explained);
    assert!(
        !warns_all_nodes_scan(tree),
        "{query}: a SEARCH-driven start carries no AllNodesScan warning: {tree:?}",
    );
    assert!(
        !has_notification(&explained, NotificationKind::AllNodesScan),
        "{query}: no AllNodesScan notification: {:?}",
        explained.notifications(),
    );

    let profiled = run_with_params(conn, &format!("PROFILE {query}"), params);
    let operator = match_operator(plan(&profiled));
    assert_eq!(
        metrics(operator).expect("stamped metrics").db_hits,
        1,
        "{query}: the search index answers the clause in one store read, not a \
         501-node scan: {operator:?}",
    );
    assert!(
        !warns_all_nodes_scan(plan(&profiled)),
        "{query}: PROFILE carries no AllNodesScan warning: {:?}",
        plan(&profiled),
    );
}

#[test]
fn a_fulltext_search_drives_the_start_and_carries_no_scan_warning() {
    let mut conn = search_store();
    // Base shape: a label-less node the SEARCH binds.
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (FULLTEXT INDEX names FOR 'delta' LIMIT 5) RETURN n.name",
        BTreeMap::new(),
    );
    // Syntactic perturbation: the label the index is declared on.
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n:Person) SEARCH n IN (FULLTEXT INDEX names FOR 'delta' LIMIT 5) RETURN n.name",
        BTreeMap::new(),
    );
    // With an outer WHERE (the entity-side post-filter).
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (FULLTEXT INDEX names FOR 'delta' LIMIT 5) \
         WHERE n.name <> 'other' RETURN n.name",
        BTreeMap::new(),
    );
    // A parameterized query string has the same plan.
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (FULLTEXT INDEX names FOR $q LIMIT 5) RETURN n.name",
        BTreeMap::from([("q".to_string(), Value::String("delta".into()))]),
    );
}

#[test]
fn a_vector_search_drives_the_start_and_carries_no_scan_warning() {
    let mut conn = search_store();
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (VECTOR INDEX embeds FOR [1.0, 0.0] LIMIT 5) RETURN n.name",
        BTreeMap::new(),
    );
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n:Person) SEARCH n IN (VECTOR INDEX embeds FOR [1.0, 0.0] LIMIT 5) RETURN n.name",
        BTreeMap::new(),
    );
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (VECTOR INDEX embeds FOR [1.0, 0.0] LIMIT 5) \
         WHERE n.name <> 'other' RETURN n.name",
        BTreeMap::new(),
    );
    // The query vector as a parameter, the spelling hosts use.
    assert_search_drives_the_start(
        &mut conn,
        "MATCH (n) SEARCH n IN (VECTOR INDEX embeds FOR $v LIMIT 5) RETURN n.name",
        BTreeMap::from([(
            "v".to_string(),
            Value::List(vec![Value::Float(1.0), Value::Float(0.0)].into()),
        )]),
    );
}

#[test]
fn an_optional_search_drives_the_start_and_carries_no_scan_warning() {
    let mut conn = search_store();
    assert_search_drives_the_start(
        &mut conn,
        "OPTIONAL MATCH (n) SEARCH n IN (FULLTEXT INDEX names FOR 'delta' LIMIT 5) RETURN n.name",
        BTreeMap::new(),
    );
}

/// The negative half: a genuine label-less scan still warns, with and
/// without a `WHERE`, while the store carries a property index. Suppression
/// is the SEARCH's, never the label-less shape's.
#[test]
fn a_genuine_label_less_scan_still_warns_all_nodes_scan() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE INDEX person_name FOR (n:Person) ON (n.name)",
    );
    for query in [
        "MATCH (n) RETURN n",
        "MATCH (n) WHERE n.name = 'ada' RETURN n",
    ] {
        let explained = run(&mut conn, &format!("EXPLAIN {query}"));
        assert!(
            warns_all_nodes_scan(plan(&explained)),
            "{query}: the label-less scan keeps its AllNodesScan warning: {:?}",
            plan(&explained),
        );
        assert!(
            has_notification(&explained, NotificationKind::AllNodesScan),
            "{query}: and its notification: {:?}",
            explained.notifications(),
        );
    }
}
