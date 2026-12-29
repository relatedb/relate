//! ADR-1065's whole-column aggregate lane: the ungrouped and grouped
//! `count`/`sum`/`avg`/`min`/`max` folds answer from the pushed store fold —
//! the zone map for a whole group's count/extremum, the group's typed column
//! for an encoded sum/avg or a contiguous slice, and only a scattered
//! slice's kept cells — so a folded statement reads each touched group's
//! column once and the aggregate operand builds no per-row property value.
//! Answers are identical store-on and store-off over nulls, mixed-type keys
//! and a write overlay, and the row-count-only shapes (a group by `id(n)` or
//! an expression) decode no column at all.
//!
//! A child module of the parity binary (its own binary for the preview-Once
//! rule); the file split keeps the root under the 1000-line gate.

use std::collections::BTreeMap;

use relate::{Database, OpenOptions};

use super::plan_shape::plan_operators;
use super::{counters, exclusive, rows_with, seeded_statements, store_on};

/// 64 `:W` rows in 8-row row groups: `v` absent on a seventh of them, a
/// string `s`, and `g` cycling so an expression key has four groups.
const W_SEED: [&str; 2] = [
    "UNWIND range(0, 63) AS i CREATE (:W {g: i % 4, s: 'v' + toString(i), v: i})",
    "MATCH (n:W) WHERE n.v % 7 = 0 REMOVE n.v",
];

fn seed_nulls_and_absent_v() -> (tempfile::TempDir, Database, tempfile::TempDir, Database) {
    let on = relate_executor::with_column_group_rows(8, || seeded_statements(&W_SEED, store_on()));
    let off = relate_executor::with_column_group_rows(8, || {
        seeded_statements(&W_SEED, OpenOptions::default())
    });
    (on.0, on.1, off.0, off.1)
}

/// The ungrouped whole-column aggregates answer through the store's pushed
/// fold: every probe's rows equal the store-off oracle, at least one chunk
/// folds, each touched row group's column decodes at most once, and no
/// per-row property cell is read (the aggregate operands never reach
/// `node_prop_batch`). The perturbation spellings — inline vs clause
/// `WHERE`, `$param` vs literal, `OR`, a reversed comparison, a no-match
/// filter — keep the `EagerAggregation` operator store-on and store-off.
#[test]
fn ungrouped_whole_column_aggregates_fold_with_one_decode_per_group() {
    let _exclusive = exclusive();
    let (_on_dir, on_db, _off_dir, off_db) = seed_nulls_and_absent_v();
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    let literal = BTreeMap::new();
    let param = BTreeMap::from([("lim".to_string(), relate::Value::Int(5))]);
    // Whether the statement's scan is unfiltered (a whole-group fold reads no
    // single cell then), and whether the interpreter's 0-hop lane admits the
    // shape at all: an inline pattern predicate runs the general aggregate
    // path, which reaches no store fold.
    let cases: [(&str, &BTreeMap<String, relate::Value>, bool, bool); 13] = [
        ("MATCH (n:W) RETURN count(n.v) AS v", &literal, true, true),
        ("MATCH (n:W) RETURN sum(n.v) AS v", &literal, true, true),
        ("MATCH (n:W) RETURN avg(n.v) AS v", &literal, true, true),
        ("MATCH (n:W) RETURN min(n.v) AS v", &literal, true, true),
        ("MATCH (n:W) RETURN max(n.v) AS v", &literal, true, true),
        (
            "MATCH (n:W) RETURN count(n.v) AS c, sum(n.v) AS s, avg(n.v) AS a, \
             min(n.v) AS lo, max(n.v) AS hi",
            &literal,
            true,
            true,
        ),
        (
            "MATCH (n:W) WHERE n.v > 5 RETURN count(n.v) AS v",
            &literal,
            false,
            true,
        ),
        (
            "MATCH (n:W) WHERE n.v > 5 RETURN min(n.v) AS v",
            &literal,
            false,
            true,
        ),
        (
            "MATCH (n:W) WHERE 5 < n.v RETURN max(n.v) AS v",
            &literal,
            false,
            true,
        ),
        (
            "MATCH (n:W {v: 5}) RETURN count(n.v) AS v",
            &literal,
            false,
            false,
        ),
        (
            "MATCH (n:W WHERE n.v > 5) RETURN sum(n.v) AS v",
            &literal,
            false,
            true,
        ),
        (
            "MATCH (n:W) WHERE n.v >= $lim RETURN count(n.v) AS v",
            &param,
            false,
            true,
        ),
        (
            "MATCH (n:W) WHERE n.v = 5 OR n.v = 9 RETURN count(n.v) AS v",
            &literal,
            false,
            true,
        ),
    ];
    for (statement, params, unfiltered, folds_expected) in cases {
        let before = counters(&on_db);
        let _ = relate_executor::take_store_folds();
        let _ = relate_executor::take_vortex_point_reads();
        let on_rows = rows_with(&mut on, statement, params);
        let folds = relate_executor::take_store_folds();
        let point_reads = relate_executor::take_vortex_point_reads();
        let after = counters(&on_db);
        assert_eq!(
            on_rows,
            rows_with(&mut off, statement, params),
            "store-on diverged: {statement}"
        );
        if folds_expected {
            assert!(
                folds > 0,
                "the statement never reached the store fold: {statement}"
            );
            assert_eq!(
                point_reads, 0,
                "a folded aggregate reads no point cell: {statement}"
            );
        }
        if unfiltered {
            assert_eq!(
                after.decoded_cells - before.decoded_cells,
                0,
                "a whole-group fold reads no single cell: {statement}"
            );
        }
        assert!(
            after.chunk_decodes - before.chunk_decodes <= 8,
            "one decode per touched row group (8 groups), got {} on {statement}",
            after.chunk_decodes - before.chunk_decodes
        );
        // The plan-shape invariant: PROFILE runs the interpreter, and the
        // store tier answers over the same `EagerAggregation` operator.
        let off_ops = plan_operators(&mut off, statement, params);
        assert_eq!(
            plan_operators(&mut on, statement, params),
            off_ops,
            "the store tier moved the aggregate plan: {statement}"
        );
        assert!(
            off_ops
                .iter()
                .any(|operator| operator == "EagerAggregation"),
            "the ungrouped aggregate left its operator: {statement}: {off_ops:?}"
        );
    }
}

/// The grouped whole-column aggregates — grouped by the very column they
/// aggregate, with a clause `WHERE` and a `$param` — answer through the fold
/// and equal the store-off oracle.
#[test]
fn grouped_whole_column_aggregates_fold_per_group() {
    let _exclusive = exclusive();
    let (_on_dir, on_db, _off_dir, off_db) = seed_nulls_and_absent_v();
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    let literal = BTreeMap::new();
    let param = BTreeMap::from([("lim".to_string(), relate::Value::Int(5))]);
    let cases: [(&str, &BTreeMap<String, relate::Value>); 7] = [
        (
            "MATCH (n:W) RETURN n.v AS k, count(n.v) AS v ORDER BY k",
            &literal,
        ),
        (
            "MATCH (n:W) RETURN n.v AS k, min(n.v) AS v ORDER BY k",
            &literal,
        ),
        (
            "MATCH (n:W) RETURN n.v AS k, max(n.v) AS v ORDER BY k",
            &literal,
        ),
        (
            "MATCH (n:W) RETURN n.v AS k, avg(n.v) AS v ORDER BY k",
            &literal,
        ),
        (
            "MATCH (n:W) WHERE n.v > 5 RETURN n.v AS k, sum(n.v) AS v ORDER BY k",
            &literal,
        ),
        (
            "MATCH (n:W) WHERE n.v >= $lim RETURN n.v AS k, count(n.v) AS v ORDER BY k",
            &param,
        ),
        (
            "MATCH (n:W) RETURN n.g AS k, count(n.v) AS c, sum(n.v) AS s, \
             min(n.v) AS lo, max(n.v) AS hi ORDER BY k",
            &literal,
        ),
    ];
    for (statement, params) in cases {
        let _ = relate_executor::take_store_folds();
        let on_rows = rows_with(&mut on, statement, params);
        let folds = relate_executor::take_store_folds();
        assert_eq!(
            on_rows,
            rows_with(&mut off, statement, params),
            "store-on diverged: {statement}"
        );
        assert!(
            folds > 0,
            "the grouped aggregate never reached the store fold: {statement}"
        );
    }
}

/// A row-count-only grouped fold over `id(n)` reads no column: it answers
/// from the caller's group slots alone (zero decoded cells, zero chunk
/// decodes). An expression key over a carried property is grouped by the
/// store's encoded key column instead: the key column decodes once per
/// touched row group, no per-row cell or cursor read is paid, and the
/// answers equal the store-off oracle.
#[test]
fn row_count_only_grouped_aggregates_decode_only_the_key_column() {
    let _exclusive = exclusive();
    let (_on_dir, on_db, _off_dir, off_db) = seed_nulls_and_absent_v();
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    let _ = relate_executor::take_store_folds();
    let before = counters(&on_db);
    let statement = "MATCH (n:W) RETURN id(n) AS i, count(n) AS c ORDER BY i";
    let params = BTreeMap::new();
    assert_eq!(
        rows_with(&mut on, statement, &params),
        rows_with(&mut off, statement, &params)
    );
    let after = counters(&on_db);
    assert!(
        relate_executor::take_store_folds() > 0,
        "the id-grouped count never reached the store fold"
    );
    assert_eq!(
        after.decoded_cells - before.decoded_cells,
        0,
        "a row-count-only fold reads no cell"
    );
    assert_eq!(
        after.chunk_decodes - before.chunk_decodes,
        0,
        "a row-count-only fold decodes no column"
    );

    // The expression key over the carried property: the store groups by the
    // encoded column's cells and the executor maps each distinct cell through
    // the expression — no per-row key read, no per-row value.
    let _ = relate_executor::take_store_folds();
    let _ = relate_executor::take_column_fold_answers();
    let _ = relate_executor::take_vortex_point_reads();
    let _ = relate_executor::take_vortex_cursor_hits();
    let before = counters(&on_db);
    let statement = "MATCH (n:W) RETURN n.g % 2 AS b, count(n) AS c ORDER BY b";
    assert_eq!(
        rows_with(&mut on, statement, &params),
        rows_with(&mut off, statement, &params)
    );
    let after = counters(&on_db);
    assert!(
        relate_executor::take_column_fold_answers() > 0,
        "the expression-grouped count never reached the carried-column fold"
    );
    assert_eq!(
        relate_executor::take_vortex_point_reads(),
        0,
        "the expression key reads no store point cell"
    );
    assert_eq!(
        relate_executor::take_vortex_cursor_hits(),
        0,
        "the expression key reads no cursor cell"
    );
    assert_eq!(
        after.decoded_cells - before.decoded_cells,
        0,
        "no per-cell row value is materialized for the key"
    );
    // Eight 8-row groups: the key column decodes once per touched group.
    assert!(
        after.chunk_decodes - before.chunk_decodes <= 8,
        "one key-column decode per touched row group, got {}",
        after.chunk_decodes - before.chunk_decodes
    );
}

/// Generated data with nulls, absent keys and a mixed-type key answers every
/// whole-column aggregate identically store-on and store-off, inside an
/// uncommitted write overlay too (the store's fold declines the delta rows
/// and the decoded offers answer them).
#[test]
fn whole_column_aggregates_match_store_off_over_generated_data() {
    let _exclusive = exclusive();
    // Three value kinds under one key (`m`), absent `v` on a quarter of the
    // rows, a string `s` and a boolean `b`: the mixed key stays residual on
    // both arms.
    const MIXED: [&str; 2] = [
        "UNWIND range(0, 47) AS i CREATE (:X {m: CASE i % 3 \
         WHEN 0 THEN i WHEN 1 THEN toString(i) ELSE toFloat(i) END, \
         g: i % 5, b: i % 2 = 0, v: i * 2})",
        "MATCH (n:X) WHERE n.v % 4 = 0 REMOVE n.v",
    ];
    let (_off_dir, off_db) = seeded_statements(&MIXED, OpenOptions::default());
    let (_on_dir, on_db) = seeded_statements(&MIXED, store_on());
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    let statements = [
        "MATCH (n:X) RETURN count(n.v) AS c, sum(n.v) AS s, avg(n.v) AS a, \
         min(n.v) AS lo, max(n.v) AS hi",
        "MATCH (n:X) RETURN n.g AS k, count(n.v) AS c, sum(n.v) AS s, min(n.v) AS lo, \
         max(n.v) AS hi ORDER BY k",
        "MATCH (n:X) RETURN count(n.m) AS c, min(n.m) AS lo, max(n.m) AS hi",
        "MATCH (n:X) RETURN n.b AS k, count(n) AS c, sum(n.v) AS s ORDER BY k",
        "MATCH (n:X) WHERE n.v IS NULL RETURN count(n.v) AS c, sum(n.v) AS s",
        "MATCH (n:X) WHERE n.v IS NOT NULL RETURN n.g AS k, min(n.v) AS lo ORDER BY k",
    ];
    for statement in statements {
        assert_eq!(
            rows_with(&mut on, statement, &BTreeMap::new()),
            rows_with(&mut off, statement, &BTreeMap::new()),
            "store-on diverged over generated data: {statement}"
        );
    }

    // The write overlay: the store's fold declines a batch holding a delta
    // row, and both arms answer the uncommitted state through the offers.
    on.begin().unwrap();
    off.begin().unwrap();
    for conn in [&mut on, &mut off] {
        conn.query("CREATE (:X {m: 1, g: 0, v: 1000, b: true})")
            .unwrap();
        conn.query("MATCH (n:X) WHERE n.g = 1 SET n.v = 7").unwrap();
        conn.query("MATCH (n:X) WHERE n.g = 2 REMOVE n.v").unwrap();
    }
    for statement in statements {
        assert_eq!(
            rows_with(&mut on, statement, &BTreeMap::new()),
            rows_with(&mut off, statement, &BTreeMap::new()),
            "the overlay diverged store-on: {statement}"
        );
    }
    on.rollback().unwrap();
    off.rollback().unwrap();
}
