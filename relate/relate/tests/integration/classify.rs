//! `Connection::classify`: the access gate's classifier — the plan-derived
//! query type (ADR-0162/ADR-0332), structured plan tree and plan-time
//! notifications (ADR-0363) of the statement **as sent**, with no `EXPLAIN`
//! wrapped around the caller's text. Classifying never executes — a
//! `PROFILE`-prefixed write included — and a syntax error echoes the
//! caller's own statement with the caller's own caret column.

use std::collections::BTreeMap;

use crate::common;

use relate::{QueryType, Value};

use common::fixtures::connection;
use common::plan::{find_node, plan};
use common::rows::scalar_one;

#[test]
fn classify_reports_the_query_type_and_plan_of_the_statement_as_sent() {
    let mut conn = connection();
    for (src, expected) in [
        ("MATCH (n:Person) RETURN n.name", QueryType::Read),
        ("CREATE (p:Person {name: 'A'})", QueryType::Write),
        ("MATCH (n) SET n.x = 1", QueryType::Write),
        ("MATCH (n) SET n.x = 1 RETURN n", QueryType::ReadWrite),
        (
            "CREATE INDEX idx FOR (n:Person) ON (n.name)",
            QueryType::Schema,
        ),
    ] {
        let result = conn.classify(src, BTreeMap::new()).unwrap();
        assert_eq!(result.header.query_type, expected, "{src}");
        // The classification carries no data of its own, like EXPLAIN.
        assert!(result.header.columns.is_empty(), "{src}");
        assert!(result.rows.is_empty(), "{src}");
        assert!(result.plan.is_some(), "{src}");
    }
    // Nothing executed: no nodes, no index.
    assert_eq!(
        scalar_one(&mut conn, "MATCH (n) RETURN count(n) AS c"),
        Value::Int(0)
    );
    // Only the two default lookup indexes every store carries.
    let indexes = conn.query("SHOW INDEXES").unwrap();
    assert_eq!(indexes.rows.len(), 2, "classify created no index");
}

#[test]
fn classify_stamps_the_same_tree_and_notifications_as_the_explain_run() {
    let mut conn = connection();
    conn.query("CREATE (:Person), (:City)").unwrap();
    // One producer, one plan (ADR-0359): the classification's tree is the
    // EXPLAIN run's tree, and its notifications are the plan-time list the
    // MCP envelope carries (ADR-0363 decision 10).
    let classified = conn
        .classify("MATCH (a:Person), (b:City) RETURN a, b", BTreeMap::new())
        .unwrap();
    let explained = conn
        .query("EXPLAIN MATCH (a:Person), (b:City) RETURN a, b")
        .unwrap();
    assert_eq!(
        plan(&classified).to_value(),
        plan(&explained).to_value(),
        "classify's tree is EXPLAIN's tree"
    );
    assert_eq!(
        classified.notifications(),
        explained.notifications(),
        "classify's notifications are EXPLAIN's plan-time list"
    );
    assert!(
        classified
            .notifications()
            .iter()
            .any(|n| n.code() == "Neo.ClientNotification.Statement.CartesianProduct"),
        "the cartesian hint rides the classification: {:?}",
        classified.notifications()
    );
}

#[test]
fn classify_binds_the_calls_params() {
    let mut conn = connection();
    // The bound values ride the admission (LABS-709): a parameter-typed
    // dynamic label validates against them, so a classify that ignored the
    // call's params would never fail here.
    let classified = conn
        .classify(
            "MATCH (n:$($label)) RETURN n",
            BTreeMap::from([("label".to_string(), Value::String("Person".into()))]),
        )
        .unwrap();
    assert_eq!(classified.header.query_type, QueryType::Read);
    let error = conn
        .classify(
            "MATCH (n:$($label)) RETURN n",
            BTreeMap::from([("label".to_string(), Value::Int(1))]),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("label"),
        "the wrong-typed dynamic label fails at admission: {error}"
    );
}

#[test]
fn classify_never_executes_what_it_plans() {
    let mut conn = connection();
    // The safety invariant the read gate rests on: a planned write leaves
    // the graph untouched — under a bare preamble and under a caller-typed
    // PROFILE alike (PROFILE executes through normal dispatch when run;
    // classification only ever plans).
    for src in ["CREATE (n:Marker)", "PROFILE CREATE (n:Marker)"] {
        let classified = conn.classify(src, BTreeMap::new()).unwrap();
        assert_eq!(classified.header.query_type, QueryType::Write, "{src}");
        assert_eq!(
            scalar_one(&mut conn, "MATCH (n:Marker) RETURN count(n) AS c"),
            Value::Int(0),
            "{src} executed nothing"
        );
    }
    // A caller-typed PROFILE of a read plans as the read it wraps.
    let classified = conn
        .classify("PROFILE MATCH (n) RETURN n", BTreeMap::new())
        .unwrap();
    assert_eq!(classified.header.query_type, QueryType::Read);
    assert!(classified.rows.is_empty(), "classification returns no rows");
    // A caller-typed EXPLAIN plans its inner statement (CYPHER-prefixed
    // included): classify needs no special handling for either.
    for src in [
        "EXPLAIN MATCH (n) RETURN n",
        "CYPHER 25 EXPLAIN MATCH (n) RETURN n",
    ] {
        let classified = conn.classify(src, BTreeMap::new()).unwrap();
        assert_eq!(classified.header.query_type, QueryType::Read, "{src}");
        assert!(
            find_node(plan(&classified), "ProduceResults").is_some(),
            "{src}"
        );
    }
}

#[test]
fn classify_reports_a_syntax_error_against_the_statement_as_sent() {
    let mut conn = connection();
    for src in ["MATCH (n RETURN n", "CYPHER 25 MATCH (n RETURN n"] {
        let classified = conn.classify(src, BTreeMap::new()).unwrap_err();
        let relate::Error::Syntax(text) = classified.unlocated() else {
            panic!("a syntax error classifies as Error::Syntax: {classified}");
        };
        // CLI parity: the exact text a plain run of the same statement
        // reports — the caller's own echo, the caller's own caret column,
        // no wrapped `EXPLAIN` keyword.
        let ran = conn.query(src).unwrap_err();
        assert_eq!(
            classified.to_string(),
            ran.to_string(),
            "{src}: classify's error is the run's error"
        );
        assert!(text.contains(src), "{src} echoed as sent: {text}");
        assert!(!text.contains("EXPLAIN"), "{src}: no wrapped text: {text}");
    }
    // The caret sits under the caller's own column: `RETURN` is column 10
    // of `MATCH (n RETURN n` and column 20 of the CYPHER-prefixed form —
    // not the +8 columns a wrapped `EXPLAIN ` would add.
    let text = conn
        .classify("CYPHER 25 MATCH (n RETURN n", BTreeMap::new())
        .unwrap_err()
        .to_string();
    let caret = text
        .lines()
        .nth(2)
        .unwrap_or_else(|| panic!("the echo carries a caret line: {text}"));
    assert_eq!(caret, &format!("  {}^", " ".repeat(19)), "{text}");
}
