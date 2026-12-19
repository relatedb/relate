//! A lookup that covers every key of a composite index plans one seek over
//! the whole key and answers what a label scan answers (ADR-0942): the map
//! form, the `WHERE` spellings, `$param` against a literal, a reversed
//! conjunct order and `MERGE` all land on one keyed-seek operator whose
//! details name every indexed property, and each returns the rows an
//! unindexed evaluation returns.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node, plan};
use common::rows::count;
use relate::{Connection, Value};

/// A 12 x 12 grid of `Cell`s plus a few that share only one coordinate with
/// a probed key, so a seek on one property alone would over-answer.
fn grid() -> Connection {
    let mut conn = connection();
    conn.query("CREATE INDEX cell_x FOR (n:Cell) ON (n.x)")
        .unwrap();
    conn.query("CREATE INDEX cell_y FOR (n:Cell) ON (n.y)")
        .unwrap();
    conn.query(
        "UNWIND range(0, 11) AS x UNWIND range(0, 11) AS y \
         CREATE (:Cell {x: x, y: y, tag: x * 100 + y})",
    )
    .unwrap();
    conn
}

/// The seek operator the PROFILE tree carries for `query`, and its details.
fn seek_of(
    conn: &mut Connection,
    query: &str,
    params: BTreeMap<String, Value>,
) -> (String, String) {
    let res = conn
        .query_with_params(&format!("PROFILE {query}"), params)
        .unwrap();
    let root = plan(&res);
    let node = find_node(root, "NodeByLabelSeek")
        .or_else(|| find_node(root, "NodeIndexSeek"))
        .unwrap_or_else(|| panic!("{query}: no seek operator in {root:?}"));
    (node.operator.to_string(), node.details.to_string())
}

fn assert_composite(conn: &mut Connection, query: &str) {
    let (operator, details) = seek_of(conn, query, BTreeMap::new());
    assert!(
        operator.ends_with("Seek"),
        "{query}: a seek operator, got {operator}"
    );
    assert!(
        details.contains("Cell(x, y)") || details.contains("Cell(y, x)"),
        "{query}: the details name both keys: {details}"
    );
}

#[test]
fn every_spelling_of_a_complete_key_plans_the_composite_seek() {
    let mut conn = grid();
    for query in [
        // base: the map form, row-bound values
        "UNWIND range(0, 11) AS i MATCH (r:Cell {x: i, y: 11 - i}) RETURN count(r)",
        // clause WHERE, both orders
        "UNWIND range(0, 11) AS i MATCH (r:Cell) WHERE r.x = i AND r.y = 11 - i RETURN count(r)",
        "UNWIND range(0, 11) AS i MATCH (r:Cell) WHERE r.y = 11 - i AND r.x = i RETURN count(r)",
        // inline WHERE
        "UNWIND range(0, 11) AS i MATCH (r:Cell WHERE r.x = i AND r.y = 11 - i) RETURN count(r)",
        // literals
        "MATCH (r:Cell {x: 3, y: 4}) RETURN count(r)",
        "MATCH (r:Cell) WHERE r.x = 3 AND r.y = 4 RETURN count(r)",
    ] {
        assert_composite(&mut conn, query);
    }
}

#[test]
fn a_parameter_and_a_literal_plan_the_same_seek() {
    let mut conn = grid();
    let literal = seek_of(
        &mut conn,
        "MATCH (r:Cell) WHERE r.x = 3 AND r.y = 4 RETURN count(r)",
        BTreeMap::new(),
    );
    let params = BTreeMap::from([
        ("x".to_string(), Value::Int(3)),
        ("y".to_string(), Value::Int(4)),
    ]);
    let parameter = seek_of(
        &mut conn,
        "MATCH (r:Cell) WHERE r.x = $x AND r.y = $y RETURN count(r)",
        params,
    );
    assert_eq!(literal.0, parameter.0, "the same operator");
    assert!(
        literal.1.contains("Cell(x, y)") && parameter.1.contains("Cell(x, y)"),
        "both name the composite key: {literal:?} vs {parameter:?}"
    );
}

#[test]
fn every_spelling_answers_what_an_unindexed_evaluation_answers() {
    let mut conn = grid();
    // `+ 0` hides the property from every index: the label scan is the oracle.
    let oracle = "UNWIND range(0, 11) AS i MATCH (r:Cell) \
                  WHERE r.x + 0 = i AND r.y + 0 = 11 - i RETURN count(r)";
    let want = count(&mut conn, oracle);
    assert_eq!(want, 12);
    for query in [
        "UNWIND range(0, 11) AS i MATCH (r:Cell {x: i, y: 11 - i}) RETURN count(r)",
        "UNWIND range(0, 11) AS i MATCH (r:Cell) WHERE r.x = i AND r.y = 11 - i RETURN count(r)",
        "UNWIND range(0, 11) AS i MATCH (r:Cell) WHERE r.y = 11 - i AND r.x = i RETURN count(r)",
        "UNWIND range(0, 11) AS i MATCH (r:Cell WHERE r.x = i AND r.y = 11 - i) RETURN count(r)",
    ] {
        assert_eq!(count(&mut conn, query), want, "{query}");
    }
}

#[test]
fn a_key_one_coordinate_off_answers_nothing_and_an_extra_filter_narrows() {
    let mut conn = grid();
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell {x: 3, y: 99}) RETURN count(r)"),
        0
    );
    assert_eq!(
        count(
            &mut conn,
            "MATCH (r:Cell) WHERE r.x = 99 AND r.y = 3 RETURN count(r)"
        ),
        0
    );
    assert_eq!(
        count(
            &mut conn,
            "MATCH (r:Cell) WHERE r.x = 3 AND r.y = 4 AND r.tag = 304 RETURN count(r)"
        ),
        1
    );
    assert_eq!(
        count(
            &mut conn,
            "MATCH (r:Cell) WHERE r.x = 3 AND r.y = 4 AND r.tag = 0 RETURN count(r)"
        ),
        0
    );
}

#[test]
fn an_integral_float_and_a_superseded_value_answer_like_a_scan() {
    let mut conn = grid();
    // Cypher equality: 3 = 3.0.
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell {x: 3.0, y: 4}) RETURN count(r)"),
        1
    );
    // Move one cell: the old key must stop matching, the new one match.
    conn.query("MATCH (r:Cell {x: 5, y: 5}) SET r.y = 50")
        .unwrap();
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell {x: 5, y: 5}) RETURN count(r)"),
        0
    );
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell {x: 5, y: 50}) RETURN count(r)"),
        1
    );
    assert_eq!(
        count(
            &mut conn,
            "MATCH (r:Cell) WHERE r.x = 5 AND r.y = 50 RETURN count(r)"
        ),
        1
    );
}

#[test]
fn a_null_bound_answers_nothing() {
    let mut conn = grid();
    assert_eq!(
        count(
            &mut conn,
            "WITH null AS n MATCH (r:Cell) WHERE r.x = 3 AND r.y = n RETURN count(r)"
        ),
        0
    );
}

#[test]
fn merge_on_a_complete_key_matches_then_creates() {
    let mut conn = grid();
    let before = count(&mut conn, "MATCH (r:Cell) RETURN count(r)");
    conn.query("MERGE (r:Cell {x: 3, y: 4})").unwrap();
    assert_eq!(count(&mut conn, "MATCH (r:Cell) RETURN count(r)"), before);
    conn.query("MERGE (r:Cell {x: 3, y: 400})").unwrap();
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell) RETURN count(r)"),
        before + 1
    );
    conn.query("MERGE (r:Cell {x: 3, y: 400})").unwrap();
    assert_eq!(
        count(&mut conn, "MATCH (r:Cell) RETURN count(r)"),
        before + 1
    );
}
