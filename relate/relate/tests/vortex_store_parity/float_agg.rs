//! The float aggregate identity: a float `sum`/`avg` is order-sensitive, so
//! the store declines it and the decoded fold's own accumulation answers — the store-on answer must equal the store-off answer
//! to the bit, over a fractional key grouped by the property, grouped by the
//! label expression (which declines anyway) and ungrouped under a `WHERE`.
//!
//! A child of the parity binary, which must stay its own test binary for the
//! preview-Once rule; the file split keeps the root under the 1000-line gate.

use relate::{Connection, OpenOptions};

use super::super::exclusive;
use super::super::{seeded_store, store_on};

/// A result's cells with every float rendered as its exact bit pattern —
/// Display hides a last-ulp difference — and the other cells by their own
/// rendering.
fn float_bits(conn: &mut Connection, cypher: &str) -> Vec<Vec<String>> {
    conn.query(cypher)
        .unwrap_or_else(|error| panic!("query failed: {cypher}: {error}"))
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    relate::Value::Float(f) => format!("bits:{:016x}", f.to_bits()),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect()
}

/// The fractional key's `sum` and `avg` answer the same f64 bits on both arms.
#[test]
fn store_on_float_sum_and_avg_match_store_off_bit_for_bit() {
    let _exclusive = exclusive();
    const SEED: &str =
        "UNWIND range(0, 63) AS i CREATE (:F {grp: i % 4, k: toFloat(i) * 0.37 + 0.11})";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    let queries = [
        "MATCH (n:F) RETURN n.grp AS g, sum(n.k) AS s, avg(n.k) AS a ORDER BY g",
        "MATCH (n:F) WHERE n.k > 5.0 RETURN sum(n.k) AS s, avg(n.k) AS a",
        "MATCH (n:F) RETURN labels(n) AS l, sum(n.k) AS s, avg(n.k) AS a ORDER BY l",
    ];
    for query in queries {
        assert_eq!(
            float_bits(&mut on, query),
            float_bits(&mut off, query),
            "float bits diverged with the store on: {query}"
        );
    }
}
