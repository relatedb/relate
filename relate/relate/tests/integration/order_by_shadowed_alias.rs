//! REL8-3145: an ORDER BY key that restates a projection item is that
//! column, evaluated over the incoming row — a scalar alias that reuses
//! the item's variable (`c1.title AS t, 1 AS c1`) does not re-type it, on
//! `RETURN` and `WITH`, plain, DISTINCT and aggregating alike. A bare
//! `ORDER BY c1` still names the alias, and a key that only *contains*
//! the shadowed read (`c1.title + 'x'`) or sits under an explicit
//! `GROUP BY` still reads the projected scalar (verified live Neo4j
//! 2026.10.1). A pattern comprehension in a key joins the alias it names,
//! so a scalar alias over its node variable is a type conflict — the
//! computed spelling too (REL8-4008): a constant expression folds to the
//! scalar it denotes (`0 + 0` like `7`), and a non-node anchor reaching
//! the variable-length routes errors 22N27 instead of silently matching
//! nothing.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::rows::{assert_rejected, assert_rejected_with_params, err_text};
use relate::{Connection, QueryResult, Value};

/// Three movies, two titles: `Alien` twice, so grouping and DISTINCT are
/// both observable.
fn fixture() -> Connection {
    let mut conn = connection();
    conn.query(
        "CREATE (:Movie {title: 'Matrix'}), (:Movie {title: 'Alien'}), \
                (:Movie {title: 'Alien'})",
    )
    .unwrap();
    conn
}

/// Column `column`'s values as display strings, in row order.
fn column(result: &QueryResult, column: usize) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| match &row[column] {
            Value::String(s) => s.to_string(),
            Value::Int(i) => i.to_string(),
            other => panic!("unexpected value {other:?}"),
        })
        .collect()
}

#[test]
fn return_orders_by_the_restated_item_under_a_shadowing_alias() {
    let mut conn = fixture();
    let result = conn
        .query("MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY c1.title")
        .unwrap();
    assert_eq!(result.header.columns, ["t", "c1"]);
    assert_eq!(column(&result, 0), ["Alien", "Alien", "Matrix"]);
    assert_eq!(column(&result, 1), ["1", "1", "1"]);
    let result = conn
        .query("MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY (c1.title) DESC LIMIT 1")
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix"]);
    let result = conn
        .query("MATCH (c1:Movie) RETURN c1.title, 1 AS c1 ORDER BY c1.title DESC")
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix", "Alien", "Alien"]);
}

#[test]
fn with_orders_by_the_restated_item_under_a_shadowing_alias() {
    let mut conn = fixture();
    let result = conn
        .query("MATCH (c1:Movie) WITH c1.title AS t, 1 AS c1 ORDER BY c1.title RETURN t, c1")
        .unwrap();
    assert_eq!(column(&result, 0), ["Alien", "Alien", "Matrix"]);
    let result = conn
        .query(
            "MATCH (c1:Movie) WITH c1.title AS t, 1 AS c1 ORDER BY c1.title DESC LIMIT 1 \
             RETURN t",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix"]);
}

#[test]
fn distinct_orders_by_the_restated_item_under_a_shadowing_alias() {
    let mut conn = fixture();
    let result = conn
        .query("MATCH (c1:Movie) RETURN DISTINCT c1.title AS t, 1 AS c1 ORDER BY c1.title DESC")
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix", "Alien"]);
    let result = conn
        .query(
            "MATCH (c1:Movie) WITH DISTINCT c1.title AS t, 1 AS c1 ORDER BY c1.title \
             RETURN t",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Alien", "Matrix"]);
}

#[test]
fn aggregating_orders_by_the_restated_items_under_a_shadowing_alias() {
    let mut conn = fixture();
    let result = conn
        .query(
            "MATCH (c1:Movie) RETURN c1.title AS t, count(c1.title) AS n, 1 AS c1 \
             ORDER BY count(c1.title) DESC",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Alien", "Matrix"]);
    assert_eq!(column(&result, 1), ["2", "1"]);
    let result = conn
        .query(
            "MATCH (c1:Movie) RETURN c1.title AS t, count(c1.title) AS n, 1 AS c1 \
             ORDER BY count(c1.title)",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix", "Alien"]);
    let result = conn
        .query("MATCH (c1:Movie) RETURN count(c1.title) AS n, 1 AS c1 ORDER BY count(c1.title)")
        .unwrap();
    assert_eq!(column(&result, 0), ["3"]);
    let result = conn
        .query(
            "MATCH (c1:Movie) WITH c1.title AS t, count(c1.title) AS n, 1 AS c1 \
             ORDER BY count(c1.title) DESC RETURN t, n",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Alien", "Matrix"]);
    let result = conn
        .query(
            "MATCH (c1:Movie) RETURN c1.title AS t, count(*) AS n, 1 AS c1 \
             ORDER BY c1.title DESC",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["Matrix", "Alien"]);
}

/// A bare `ORDER BY c1` names the projected alias: every key is `1`, so
/// the order is the input order, and the alias column stays the scalar.
#[test]
fn bare_order_by_still_resolves_the_alias() {
    let mut conn = fixture();
    let result = conn
        .query("MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY c1, c1.title")
        .unwrap();
    assert_eq!(column(&result, 0), ["Alien", "Alien", "Matrix"]);
    assert_eq!(column(&result, 1), ["1", "1", "1"]);
}

/// The shapes that still read the projected scalar and fail: a key that
/// only contains the shadowed read, a key no item restates, an explicit
/// `GROUP BY`, and an aggregate over a non-aggregating projection.
#[test]
fn non_restating_keys_keep_reading_the_alias() {
    let mut conn = fixture();
    for src in [
        "MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY c1.title + 'x'",
        "MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY toUpper(c1.title)",
        "MATCH (c1:Movie) RETURN 1 AS c1 ORDER BY c1.title",
        "MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 GROUP BY ALL ORDER BY c1.title",
    ] {
        let err = err_text(conn.query(src));
        assert!(
            err.contains("property access on a non-map value"),
            "{src}: {err}"
        );
    }
    let err = err_text(
        conn.query("MATCH (c1:Movie) RETURN c1.title AS t, 1 AS c1 ORDER BY count(c1.title)"),
    );
    assert!(err.contains("InvalidAggregation"), "{err}");
}

/// A pattern comprehension in an ORDER BY key joins every outer name its
/// pattern names, and the key reads the projected alias: a scalar alias
/// over the pattern's node variable is the plan-time type conflict live
/// Neo4j raises, on an empty store and a populated one alike — the
/// literal and the computed spelling (a constant expression folds to the
/// scalar it denotes, `0 + 0` like `7`), the fixed-length and the
/// variable-length relationship.
#[test]
fn an_order_by_comprehension_over_a_scalar_alias_is_a_type_conflict() {
    let mut empty = connection();
    let mut populated = knows_fixture();
    for conn in [&mut empty, &mut populated] {
        for src in [
            "MATCH (c1:Person) RETURN 7 AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1])",
            "MATCH (c1:Person) WITH 7 AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1]) RETURN c1",
            "MATCH (c1:Person) RETURN 7 AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1]) > 0",
            "MATCH (c1:Person) RETURN 0 + 0 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
            "MATCH (c1:Person) RETURN 0 + 0 AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1])",
            "MATCH (c1:Person) RETURN 0 + 0 AS c1 \
             ORDER BY size([(c1)-[:KNOWS]-(x) | 1]) > 0",
            "MATCH (c1:Person) RETURN 1 < 2 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
            "MATCH (c1:Person) RETURN 2 * 3 - 1 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
            "MATCH (c1:Person) WITH 0 + 0 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1]) RETURN c1",
            "MATCH (c1:Person) RETURN DISTINCT 0 + 0 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
        ] {
            assert_rejected(conn, src, "VariableTypeConflict");
        }
    }
}

/// A key that restates a projection item still reads the incoming node,
/// and a node-typed alias still joins.
#[test]
fn an_order_by_comprehension_over_a_node_still_orders() {
    let mut conn = knows_fixture();
    let result = conn
        .query(
            "MATCH (c1:Person) RETURN c1.name AS t, size([(c1)-[:KNOWS]->(x) | 1]) AS s, \
             7 AS c1 ORDER BY size([(c1)-[:KNOWS]->(x) | 1]) DESC, t",
        )
        .unwrap();
    assert_eq!(column(&result, 0), ["a", "b", "c"]);
    assert_eq!(column(&result, 1), ["2", "1", "0"]);
    let result = conn
        .query("MATCH (c1:Person) RETURN c1.name AS t ORDER BY size([(c1)-[:KNOWS]->(x) | 1]), t")
        .unwrap();
    assert_eq!(column(&result, 0), ["c", "b", "a"]);
}

/// A runtime-typed alias passes planning, and a non-node value reaching
/// the comprehension's pattern fails the statement instead of sorting
/// null: the key reads a projected column, so it is not the deprecated
/// implicit-grouping resolution. The fixed-length and the variable-length
/// relationship fail alike — the quantified route (GPM/frontier) answers
/// 22N27 through the clause-entry check, not a silent empty comprehension.
#[test]
fn an_order_by_comprehension_over_a_non_node_value_fails() {
    let mut conn = knows_fixture();
    let params = BTreeMap::from([("p".to_string(), Value::Int(7))]);
    for src in [
        "MATCH (c1:Person) RETURN $p AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1])",
        "MATCH (c1:Person) WITH $p AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1]) RETURN c1",
        "MATCH (c1:Person) RETURN $p AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
        "MATCH (c1:Person) WITH $p AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1]) RETURN c1",
        // A float arithmetic expression stays per-row typed at plan time
        // (the fold is integer-only), so it fails at evaluation like a
        // parameter does.
        "MATCH (c1:Person) RETURN 0.0 + 0.0 AS c1 ORDER BY size([(c1)-[*1..2]-(x) | 1])",
    ] {
        assert_rejected_with_params(&mut conn, src, params.clone(), "Expected to be NODE");
    }
}

/// `a` knows two people, `b` one, `c` none.
fn knows_fixture() -> Connection {
    let mut conn = connection();
    conn.query(
        "CREATE (a:Person {name: 'a'}), (b:Person {name: 'b'}), (c:Person {name: 'c'}) \
         CREATE (a)-[:KNOWS]->(b), (a)-[:KNOWS]->(c), (b)-[:KNOWS]->(c)",
    )
    .unwrap();
    conn
}
