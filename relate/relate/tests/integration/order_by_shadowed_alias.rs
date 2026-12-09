//! REL8-3145: an ORDER BY key that restates a projection item is that
//! column, evaluated over the incoming row — a scalar alias that reuses
//! the item's variable (`c1.title AS t, 1 AS c1`) does not re-type it, on
//! `RETURN` and `WITH`, plain, DISTINCT and aggregating alike. A bare
//! `ORDER BY c1` still names the alias, and a key that only *contains*
//! the shadowed read (`c1.title + 'x'`) or sits under an explicit
//! `GROUP BY` still reads the projected scalar (verified live Neo4j
//! 2026.10.1).

use crate::common;

use common::fixtures::connection;
use common::rows::err_text;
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
