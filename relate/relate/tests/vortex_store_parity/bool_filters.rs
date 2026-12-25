//! Boolean combinations over the store's carried columns: a `WHERE` whose
//! leaves are each a single-key comparison or `IS [NOT] NULL` — `OR`, `NOT`,
//! a two-key `AND` and nested mixes of them — answers store-on exactly as
//! store-off, over int, float and string keys with null cells, through a
//! committed write past the store's snapshot and an uncommitted overlay. The
//! store answers these through its pushed filter (the typed group columns,
//! zone-pruned per row group), and the row evaluator answers a decline; a
//! null cell on a `NOT` leaf stays null and never survives.
//!
//! A child of the parity binary, which must stay its own test binary for the
//! preview-Once rule; the file split keeps the root under the 1000-line gate.

use relate::{Connection, OpenOptions};

use super::super::exclusive;
use super::super::{rows, seeded_store, store_on};

/// A 40-node population with null cells on every promoted key: `i` absent
/// every fifth row, `f` every fourth, `s` every third.
const SEED: &str = "UNWIND range(0, 39) AS i CREATE (:B { \
     i: CASE WHEN i % 5 = 0 THEN null ELSE i END, \
     f: CASE WHEN i % 4 = 0 THEN null ELSE toFloat(i) END, \
     s: CASE WHEN i % 3 = 0 THEN null ELSE 'n' + toString(i) END })";

/// The predicate shapes: `OR`, `NOT` (a comparison leaf and an `IS NULL`
/// spelling), a two-key `AND`, a nested mix, and the null bitmap's two
/// directions across the three key kinds.
const PREDICATES: [&str; 8] = [
    "n.i >= 30 OR n.f < 10.0",
    "NOT n.i = 10",
    "NOT (n.s = 'n5')",
    "n.i >= 10 AND n.s <> 'skip'",
    "(n.i > 30 AND n.f < 40.0) OR NOT n.s = 'n2'",
    "n.i IS NULL",
    "n.f IS NOT NULL",
    "n.s IS NULL OR n.i IS NOT NULL",
];

/// Every predicate as a row projection and as a count — the scan's rows and
/// the zero-hop count path's answer.
fn statements() -> Vec<String> {
    let mut out = Vec::with_capacity(PREDICATES.len() * 2);
    for predicate in PREDICATES {
        out.push(format!(
            "MATCH (n:B) WHERE {predicate} RETURN id(n) AS id, n.i AS i, n.f AS f, n.s AS s \
             ORDER BY id"
        ));
        out.push(format!(
            "MATCH (n:B) WHERE {predicate} RETURN count(n) AS c"
        ));
    }
    out
}

fn compare(off: &mut Connection, on: &mut Connection, phase: &str) {
    for statement in statements() {
        assert_eq!(
            rows(on, &statement),
            rows(off, &statement),
            "{phase}: store-on diverged for {statement}"
        );
    }
}

/// The base, a committed write past the snapshot that changes a boolean leaf's row, and a
/// transaction's own uncommitted write answer identically on both arms.
#[test]
fn store_on_boolean_filters_match_store_off_through_writes() {
    let _exclusive = exclusive();
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    compare(&mut off, &mut on, "base");

    // A committed write advances past the snapshot: the changed row answers its new values from the compact record.
    for conn in [&mut off, &mut on] {
        conn.query("MATCH (n:B) WHERE id(n) = 7 SET n.i = -1, n.s = 'changed'")
            .unwrap();
    }
    compare(&mut off, &mut on, "committed delta");

    // An uncommitted transaction's overlay shadows the base for its own read.
    for conn in [&mut off, &mut on] {
        conn.begin().unwrap();
        conn.query("MATCH (n:B) WHERE id(n) = 11 SET n.i = -11, n.f = -11.5")
            .unwrap();
    }
    compare(&mut off, &mut on, "uncommitted overlay");
    for conn in [&mut off, &mut on] {
        conn.rollback().unwrap();
    }
}
