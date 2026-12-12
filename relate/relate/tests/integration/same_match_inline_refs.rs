//! Same-`MATCH` cross-pattern inline predicate dependency tests (REL8-3479):
//!
//! When a comma-separated `MATCH` contains a pattern whose inline property map,
//! inline `WHERE`, or relationship property map references a variable bound by
//! an earlier pattern in the same `MATCH`, cost-based pattern reordering and
//! independent two-pattern hash-join planning must keep the producer pattern
//! ahead of the consumer regardless of label cardinalities.

use relate::{Database, Value};

#[test]
fn same_match_property_map_referencing_earlier_node_survives_smaller_second_label() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();

    // Exact reported shape: 2 `:C` nodes, 1 `:R` node — `:R` is smaller so
    // naive cardinality ordering would schedule `(r:R {i: x.room})` before `(x:C)`.
    conn.execute("CREATE (:C {room: 0}), (:C {room: 0}), (:R {i: 0})")
        .unwrap();

    let res = conn
        .query("MATCH (x:C), (r:R {i: x.room}) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(res.rows, vec![vec![Value::Int(2)]]);

    // Inline WHERE variant on the same cardinality skew.
    let res_where = conn
        .query("MATCH (x:C), (r:R WHERE r.i = x.room) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(res_where.rows, vec![vec![Value::Int(2)]]);

    // Symmetric cardinality (more `:R` than `:C`) continues to agree.
    conn.execute("CREATE (:R {i: 0}), (:R {i: 0})").unwrap();
    let res_sym = conn
        .query("MATCH (x:C), (r:R {i: x.room}) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(res_sym.rows, vec![vec![Value::Int(6)]]);
}

#[test]
fn chained_same_match_inline_dependencies_respect_topological_order() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();

    // Strictly decreasing cardinalities |A| = 4 > |B| = 2 > |C| = 1 so cost
    // ordering would invert the entire chain without dependency gating.
    conn.execute(
        "CREATE (:A {k: 7}), (:A {k: 7}), (:A {k: 7}), (:A {k: 9}), \
                (:B {k: 7}), (:B {k: 7}), \
                (:C {k: 7})",
    )
    .unwrap();

    let res = conn
        .query("MATCH (a:A), (b:B {k: a.k}), (c:C {k: b.k}) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(res.rows, vec![vec![Value::Int(6)]]);
}

#[test]
fn same_match_relationship_property_map_and_connected_peer_inline_ref() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();

    // Relationship property map referencing an earlier disconnected node.
    conn.execute(
        "CREATE (:Seed {v: 1}), (:Seed {v: 1}), (:Seed {v: 2}), \
                (:P {id: 0})-[:LINK {v: 1}]->(:Q {id: 0})",
    )
    .unwrap();
    let rel_ref = conn
        .query("MATCH (s:Seed), (p:P)-[:LINK {v: s.v}]->(q:Q) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(rel_ref.rows, vec![vec![Value::Int(2)]]);

    // Two connected patterns where the second pattern's inline property map
    // references a non-junction variable from the first pattern: HashJoinTwoPattern
    // must decline so `a` is bound before evaluating `{k: a.k}`.
    conn.execute(
        "UNWIND range(1, 20) AS i \
         CREATE (a:HA {k: i % 2})-[:HR]->(b:HB {id: i})-[:HS]->(c:HC {k: i % 2})",
    )
    .unwrap();
    let connected = conn
        .query("MATCH (a:HA)-[:HR]->(b:HB), (b)-[:HS]->(c:HC {k: a.k}) RETURN count(*) AS n")
        .unwrap();
    assert_eq!(connected.rows, vec![vec![Value::Int(20)]]);
}

#[test]
fn truly_undefined_variable_in_same_match_property_map_still_errors() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    conn.execute("CREATE (:C {room: 0}), (:R {i: 0})").unwrap();

    let err = conn
        .query("MATCH (x:C), (r:R {i: missing.room}) RETURN count(*) AS n")
        .expect_err("undefined variable must still fail");
    assert!(
        err.to_string().contains("UndefinedVariable"),
        "expected UndefinedVariable, got: {err}"
    );
}
