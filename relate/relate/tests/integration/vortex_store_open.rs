//! ADR-0703's open wiring, end to end: the typed field opts in, and an open
//! with no parquet-wide node part attaches nothing — ADR-0734's store is
//! loaded from the checkpoint's shards, never built from the live graph, so
//! an in-memory store keeps `vortex_store_attached` false and the compact
//! records answer unchanged. Compiled only behind the feature it tests.
//!
//! The negative control below depends on no preview opt-in being set for
//! the process: it shares the `integration` binary, which carries no file
//! that sets `RELATE_PREVIEW` (docs/testing/test-binaries.md).

#![cfg(feature = "vortex-store")]

use relate::{Database, OpenOptions, Value};

#[test]
fn the_typed_field_attaches_no_graph_built_store_and_answers_unchanged() {
    // An in-memory open has no parquet-wide node part, so nothing attaches
    // and the opt-in's reads are the compact records' own.
    let options = OpenOptions {
        vortex_store: true,
        ..Default::default()
    };
    let db = Database::open_with(":memory:", options).unwrap();
    assert!(!db.vortex_store_attached());
    assert_eq!(db.vortex_parts(), 0);
    let mut conn = db.connect().unwrap();
    conn.query("CREATE (:Person {name: 'ann', age: 30}), (:Person {name: 'bob', age: 40})")
        .unwrap();

    let point = conn
        .query("MATCH (p:Person {name: 'ann'}) RETURN p.age AS age")
        .unwrap();
    assert_eq!(point.rows[0][0], Value::Int(30));
    let folds = conn
        .query("MATCH (p:Person) RETURN min(p.age) AS lo, max(p.age) AS hi, count(p.age) AS n")
        .unwrap();
    assert_eq!(folds.rows[0][0], Value::Int(30));
    assert_eq!(folds.rows[0][1], Value::Int(40));
    assert_eq!(folds.rows[0][2], Value::Int(2));
}

#[test]
fn an_unopted_open_in_the_same_process_stays_default() {
    // The negative control: no field, no opt-in — the compact records
    // answer, and the same process keeps an unopted open default.
    let db = Database::open(":memory:").unwrap();
    assert!(!db.vortex_store_attached());
    let mut conn = db.connect().unwrap();
    conn.query("CREATE (:Person {name: 'bob', age: 40})")
        .unwrap();
    let row = conn
        .query("MATCH (p:Person {name: 'bob'}) RETURN p.age AS age")
        .unwrap();
    assert_eq!(row.rows[0][0], Value::Int(40));
}
