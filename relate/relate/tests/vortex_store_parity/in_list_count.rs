//! The store-on `IN`-list count (ADR-0734): a pure-count query filtered by
//! `WHERE n.<key> IN [...]` answered 0 with the Vortex store attached while
//! the store-off open answered the matching rows. The zero-hop column count
//! fold admitted the `IN` conjunct into its unit verdict, whose bounds table
//! has no membership arm and answered "no row matches", pruning every storage
//! unit; the fold now declines a non-comparison predicate to the general
//! evaluator. These tests pin the store-on answer to the store-off one for
//! `count(n)`, `count(*)`, `sum`, `min` and `max`, over a literal and a bound
//! `$param` list, Int, Float and Utf8 keys, and with a label, then run a
//! seeded differential over the predicate shapes against the five aggregates
//! on a null-bearing population through a committed delta and an uncommitted
//! overlay.
//!
//! A child of the parity binary: the store-off oracle is a second open in the
//! same process, which must stay its own test binary for the preview-Once
//! rule. The parent file sits at its 1000-line gate, so this module hangs off
//! the existing child module rather than the root.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Connection, OpenOptions, Value};
use relate_core::with_query_threads;
use relate_test_support::rng::Rng;

use super::super::exclusive;
use crate::{seeded_store, store_on};

/// A large enough population that the 0-hop parallel count engages its
/// ADR-0493 work threshold (50 000 units) and reaches the column count fold;
/// a smaller fixture answers through the general scan and never sees the bug.
const POPULATION: usize = 50_000;

/// One promoted key with the five-member list that matches it, as a literal
/// and as a `$param` value.
struct KeyList {
    key: &'static str,
    literal: &'static str,
    param: Vec<Value>,
}

fn key_lists() -> Vec<KeyList> {
    vec![
        KeyList {
            key: "k",
            literal: "[1, 2, 3, 4, 5]",
            param: (1..=5).map(Value::Int).collect(),
        },
        KeyList {
            key: "f",
            literal: "[1.0, 2.0, 3.0, 4.0, 5.0]",
            param: (1..=5).map(|i| Value::Float(f64::from(i))).collect(),
        },
        KeyList {
            key: "s",
            literal: "['v1', 'v2', 'v3', 'v4', 'v5']",
            param: (1..=5)
                .map(|i| Value::String(format!("v{i}").into()))
                .collect(),
        },
    ]
}

/// One statement's cells rendered through their Display form — a `sum` over a
/// string key is a typed error on both arms, so the outcome carries it.
fn answer(
    conn: &mut Connection,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> Result<Vec<Vec<String>>, String> {
    conn.query_with_params(cypher, params.clone())
        .map(|result| {
            result
                .rows
                .into_iter()
                .map(|row| row.iter().map(ToString::to_string).collect())
                .collect()
        })
        .map_err(|error| error.to_string())
}

/// The five aggregate projections over a key.
fn aggregates(key: &str) -> [(&'static str, String); 5] {
    [
        ("count(n)", "count(n)".to_string()),
        ("count(*)", "count(*)".to_string()),
        ("sum", format!("sum(n.{key})")),
        ("min", format!("min(n.{key})")),
        ("max", format!("max(n.{key})")),
    ]
}

/// A `WHERE n.<key> IN [...]` filter over a 50k Int/Float/Utf8 population
/// answers the store-off aggregates with the store on, for a literal and a
/// bound `$param` list, unlabelled and on the label.
#[test]
fn store_on_in_list_count_matches_store_off() {
    let _exclusive = exclusive();
    let seed = format!(
        "UNWIND range(0, {}) AS i CREATE (:Item {{k: i, f: toFloat(i), s: 'v' + toString(i)}})",
        POPULATION - 1
    );
    let (_off_dir, off) = seeded_store(OpenOptions::default(), seed.as_str());
    let (_on_dir, on) = seeded_store(store_on(), seed.as_str());
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut off = off.connect().unwrap();
    let mut on = on.connect().unwrap();

    // Pin the query threads so the 0-hop count's parallel budget is decided
    // the same way on every host and the column count fold is always reached.
    with_query_threads(4, || {
        for list in key_lists() {
            let param = BTreeMap::from([("xs".to_string(), Value::List(Arc::new(list.param)))]);
            for label in ["", ":Item"] {
                for (filter, params) in [
                    (
                        format!("n.{} IN {}", list.key, list.literal),
                        BTreeMap::<String, Value>::new(),
                    ),
                    (format!("n.{} IN $xs", list.key), param.clone()),
                ] {
                    for (agg, projection) in aggregates(list.key) {
                        let query =
                            format!("MATCH (n{label}) WHERE {filter} RETURN {projection} AS v");
                        assert_eq!(
                            answer(&mut on, &query, &params),
                            answer(&mut off, &query, &params),
                            "the store-on `{agg}` diverged on `{query}`"
                        );
                    }
                    // The acceptance's pinned answer: the five matching rows.
                    for count in ["count(n)", "count(*)"] {
                        let query = format!("MATCH (n{label}) WHERE {filter} RETURN {count} AS v");
                        assert_eq!(
                            answer(&mut on, &query, &params),
                            Ok(vec![vec!["5".to_string()]]),
                            "the store-on `{query}` must answer 5"
                        );
                    }
                }
            }
        }
    });
}

/// The predicate shapes the differential crosses with the aggregate folds.
/// The seeded literals stay inside the fixture's value domain so every shape
/// matches some rows.
fn predicate_shapes(rng: &mut Rng) -> Vec<String> {
    let a = rng.pick(&["-3", "0", "1", "5", "9", "12", "17", "41"]);
    let b = rng.pick(&["-3", "0", "1", "5", "9", "12", "17", "41"]);
    vec![
        format!("n.k IN [{a}, {b}, 100]"),
        format!("(n.k = {a}) OR (n.s = 'v2')"),
        format!("NOT (n.k = {a})"),
        "n.k IS NULL".to_string(),
        "n.k IS NOT NULL".to_string(),
        format!("n.k >= {a}"),
        format!("{a} < n.k"),
        format!("n.k > {a} AND n.s <> 'v1'"),
        format!("n.f = {a}.0"),
    ]
}

/// One phase's grid: the nine predicate shapes crossed with the five
/// aggregate projections, unlabelled and on the label, on both arms. Returns
/// the number of comparisons and the first divergence, if any.
fn differential(
    on: &mut Connection,
    off: &mut Connection,
    rng: &mut Rng,
) -> (usize, Option<String>) {
    let none = BTreeMap::new();
    let mut comparisons = 0usize;
    for predicate in predicate_shapes(rng) {
        for label in ["", ":D"] {
            for (name, projection) in aggregates("k") {
                let query = format!("MATCH (n{label}) WHERE {predicate} RETURN {projection} AS v");
                comparisons += 1;
                let on_rows = answer(on, &query, &none);
                let off_rows = answer(off, &query, &none);
                if on_rows != off_rows {
                    return (
                        comparisons,
                        Some(format!(
                            "`{name}` on `{query}`: on {on_rows:?} off {off_rows:?}"
                        )),
                    );
                }
            }
        }
    }
    (comparisons, None)
}

/// A seeded differential over the predicate shapes against `count(n)`,
/// `count(*)`, `sum`, `min` and `max` reports zero mismatches on a 50k
/// null-bearing population, through a committed write past the store's snapshot and a transaction's
/// uncommitted overlay.
#[test]
fn store_on_predicate_aggregate_differential_matches_store_off() {
    let _exclusive = exclusive();
    let seed = format!(
        "UNWIND range(0, {}) AS i CREATE (:D {{k: CASE WHEN i % 5 = 0 THEN null ELSE i END, \
         f: CASE WHEN i % 4 = 0 THEN null ELSE toFloat(i) END, \
         s: CASE WHEN i % 3 = 0 THEN null ELSE 'v' + toString(i % 4) END}})",
        POPULATION - 1
    );
    let (_off_dir, off) = seeded_store(OpenOptions::default(), seed.as_str());
    let (_on_dir, on) = seeded_store(store_on(), seed.as_str());
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut off = off.connect().unwrap();
    let mut on = on.connect().unwrap();

    let mut rng = Rng(0x5EED_CAFE_F00D);
    let mut comparisons = 0usize;
    let mut mismatches = Vec::new();
    let mut phase = |on: &mut Connection, off: &mut Connection, rng: &mut Rng| {
        let (total, divergence) = differential(on, off, rng);
        comparisons += total;
        if let Some(divergence) = divergence {
            mismatches.push(divergence);
        }
    };

    with_query_threads(4, || {
        // The base checkpoint answers the grid.
        phase(&mut on, &mut off, &mut rng);

        // A committed write past the snapshot: an updated key on both arms, plus a row the
        // checkpoint never held.
        for conn in [&mut on, &mut off] {
            conn.query("MATCH (n:D) WHERE n.k = 2 SET n.k = 2002")
                .unwrap();
            conn.query("CREATE (:E {k: 50000, f: 50000.0, s: 'v9'})")
                .unwrap();
        }
        phase(&mut on, &mut off, &mut rng);

        // A transaction's own uncommitted write is the write overlay.
        for conn in [&mut on, &mut off] {
            conn.begin().unwrap();
            conn.query("MATCH (n:D) WHERE n.k = 7 SET n.k = 3003")
                .unwrap();
        }
        phase(&mut on, &mut off, &mut rng);
        for conn in [&mut on, &mut off] {
            conn.rollback().unwrap();
        }
    });

    assert!(comparisons >= 270, "the grid ran {comparisons} comparisons");
    assert_eq!(
        mismatches,
        Vec::<String>::new(),
        "the store-on differential diverged: {mismatches:?} ({comparisons} comparisons)"
    );
}
