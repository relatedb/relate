//! The hidden `LOAD CSV` position columns through the projection shapes
//! (ADR-0731); the per-clause cases stay in `load_csv.rs`.

use relate::Value;

use crate::common;
use common::load_csv::store_with;
use common::rows::{rows, run};

/// A `MATCH` finishing in its sink projects a `WITH` before the next
/// clause reads it; the position columns ride through that projection, so
/// `linenumber()` and `file()` still answer after `MATCH … WITH b`, and an
/// `ORDER BY` key may read them.
#[test]
fn linenumber_and_file_survive_a_match_sink_projection() {
    let (_dir, db) = store_with("nums.csv", b"1\n2\n");
    let mut conn = db.connect().unwrap();
    run(&mut conn, "CREATE (:B {k: 7})");
    let file = || Value::String("nums.csv".into());
    let cases = [
        // The single-`MATCH` sink, then two chained, then an ordered window.
        "MATCH (b:B) WITH b RETURN linenumber() AS n, file() AS f",
        "MATCH (a:B) MATCH (b:B) WITH b RETURN linenumber() AS n, file() AS f",
        "MATCH (b:B) WITH b ORDER BY b.k LIMIT 5 RETURN linenumber() AS n, file() AS f",
    ];
    for tail in cases {
        let query = format!("LOAD CSV FROM 'nums.csv' AS r {tail} ORDER BY n");
        assert_eq!(
            rows(&mut conn, &query),
            vec![vec![Value::Int(1), file()], vec![Value::Int(2), file()]],
            "{query}"
        );
    }
    // A key reading the position columns orders the window: descending
    // line numbers come back 2, 1.
    let desc = rows(
        &mut conn,
        "LOAD CSV FROM 'nums.csv' AS r MATCH (b:B) \
         WITH b ORDER BY linenumber() DESC LIMIT 5 RETURN linenumber() AS n",
    );
    assert_eq!(desc, vec![vec![Value::Int(2)], vec![Value::Int(1)]]);
    // The hidden columns never surface as a binding.
    let starred = run(
        &mut conn,
        "LOAD CSV FROM 'nums.csv' AS r MATCH (b:B) WITH b, r RETURN * LIMIT 1",
    );
    let mut columns = starred.header.columns.clone();
    columns.sort();
    assert_eq!(columns, ["b", "r"]);
}
