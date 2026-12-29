//! ADR-1065's carried-column key fold: one carried key column is grouped by
//! the store itself, per row group, and answers once per distinct cell —
//! the key never materializes per row and the executor reads no key cell per
//! row. The cells map to their Cypher keys (the property, its literal
//! `substring`, or a single-property expression), the partials land through
//! the lane's accumulators, and the answers equal the store-off oracle.
//!
//! A child module of the parity binary (its own binary for the preview-Once
//! rule); the file split keeps the root under the 1000-line gate.

use std::collections::BTreeMap;

use relate::OpenOptions;
use relate_core::with_query_threads;

use super::plan_shape::plan_operators;
use super::{counters, exclusive, rows_with, seeded_in_groups, store_on};

/// 64 `:W` rows sealed into 8-row groups: `g` cycles so a grouping key
/// repeats across row-group boundaries, `s` is a string with two absent
/// cells, `v` an int with absent cells, `f` a float, and 16 `:Other` nodes
/// carry a mixed-type `m` — an operand the store never groups by.
const SEED: [&str; 3] = [
    "UNWIND range(0, 63) AS i CREATE (:W {g: i % 10, s: 'v' + toString(i % 12), \
     v: i % 7, f: toFloat(i % 5)})",
    "MATCH (n:W) WHERE n.v % 9 = 0 REMOVE n.v",
    "UNWIND range(0, 15) AS i CREATE (:Other {g: i % 3, s: 'o' + toString(i % 2), \
     m: CASE i % 3 WHEN 0 THEN i WHEN 1 THEN toString(i) ELSE toFloat(i) END})",
];

/// The key shapes and the syntactic perturbations the 0-hop grouped lane
/// admits. `pushed` marks the shapes whose answers the carried-column key
/// fold must answer: the lane's clause conjuncts ride the batch scan into the
/// fold, while an inline pattern predicate runs the planner's separate
/// aggregate route (it keeps the store-off answer and plan, never the fold).
const CASES: [(&str, bool); 12] = [
    (
        "MATCH (n:W) RETURN n.g % 2 AS b, count(n) AS c ORDER BY b",
        true,
    ),
    (
        "MATCH (n:W) RETURN n.s AS k, count(n) AS c, min(n.v) AS lo ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) RETURN n.v AS k, count(n.v) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) RETURN substring(n.s, 1, 2) AS p, count(n) AS c ORDER BY p",
        true,
    ),
    (
        "MATCH (n:W) RETURN n.f AS k, count(n) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) WHERE n.v > 1 RETURN n.s AS k, count(n) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) WHERE n.v > $lim RETURN n.s AS k, count(n) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) WHERE 1 < n.v RETURN n.g % 2 AS b, count(n) AS c ORDER BY b",
        true,
    ),
    (
        "MATCH (n:W) WHERE n.v = 1 OR n.v = 3 RETURN n.s AS k, count(n) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W) WHERE NOT n.v = 1 RETURN n.v AS k, count(n) AS c ORDER BY k",
        true,
    ),
    (
        "MATCH (n:W WHERE n.v > 1) RETURN n.s AS k, count(n) AS c ORDER BY k",
        false,
    ),
    (
        "MATCH (n:W {g: 1}) RETURN n.s AS k, count(n) AS c ORDER BY k",
        false,
    ),
];

/// Every shape answers store-on exactly as store-off; a pushed shape reaches
/// the carried-column key fold with one cell-to-key evaluation per distinct
/// cell (never per row), reads no store point or per-cell row value, keeps
/// its decodes bounded by the touched row groups, and the fold's bucket table
/// stays within its batch. The plan operator tree is the same on both opens.
#[test]
fn column_key_shapes_answer_on_the_pushed_column_fold() {
    let _exclusive = exclusive();
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    let literal = BTreeMap::new();
    let param = BTreeMap::from([("lim".to_string(), relate::Value::Int(1))]);
    // The 64 `:W` rows seal into 8-row groups: 8 groups touch a whole-label
    // scan.
    const GROUPS: u64 = 8;

    for (statement, pushed) in CASES {
        let params = if statement.contains("$lim") {
            &param
        } else {
            &literal
        };
        let _ = relate_executor::take_column_fold_answers();
        let _ = relate_executor::take_column_fold_key_evals();
        let _ = relate_executor::take_keyed_buckets_max();
        let _ = relate_executor::take_keyed_fold_ids_max();
        let _ = relate_executor::take_vortex_point_reads();
        let before = counters(&on_db);
        let (answer, answers, evals) = with_query_threads(1, || {
            let answer = rows_with(&mut on, statement, params);
            (
                answer,
                relate_executor::take_column_fold_answers(),
                relate_executor::take_column_fold_key_evals(),
            )
        });
        let after = counters(&on_db);
        let buckets = relate_executor::take_keyed_buckets_max();
        let batch = relate_executor::take_keyed_fold_ids_max();
        let point_reads = relate_executor::take_vortex_point_reads();
        assert_eq!(
            answer,
            rows_with(&mut off, statement, params),
            "store-on diverged: {statement}"
        );
        if pushed {
            assert!(
                answers > 0,
                "the shape never reached the carried-column key fold: {statement}"
            );
            assert!(
                evals <= answers,
                "one cell-to-key evaluation per distinct cell, never per row: \
                 {evals} evaluations for {answers} answers on {statement}"
            );
            assert!(
                buckets > 0 && buckets <= batch,
                "the bucket table is bounded by its batch: {buckets} > {batch} on {statement}"
            );
            assert_eq!(point_reads, 0, "no store point cell is read: {statement}");
            assert_eq!(
                after.cursor_cells - before.cursor_cells,
                0,
                "no per-row cursor cell is read: {statement}"
            );
            assert_eq!(
                after.decoded_cells - before.decoded_cells,
                0,
                "no per-cell row value is materialized: {statement}"
            );
            // One typed column decode per touched row group per column the
            // shape reads (the key plus each operand).
            assert!(
                after.chunk_decodes - before.chunk_decodes <= GROUPS * 3,
                "one decode per touched row group per column, got {} on {statement}",
                after.chunk_decodes - before.chunk_decodes
            );
        }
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
            "the grouped aggregate left its operator: {statement}: {off_ops:?}"
        );
    }
}

/// The carried-column key fold is a declared specialisation (ADR-1010): its
/// test-hook off switch runs the general key-column/per-row fold over the
/// same rows, answers identically, and reports no column-fold answers.
#[test]
fn the_column_fold_off_switch_runs_the_general_path() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    relate_executor::set_column_fold_enabled(false);
    for (statement, _) in [
        (
            "MATCH (n:W) RETURN n.g % 2 AS b, count(n) AS c ORDER BY b",
            true,
        ),
        (
            "MATCH (n:W) RETURN n.s AS k, count(n) AS c ORDER BY k",
            true,
        ),
        (
            "MATCH (n:W) WHERE n.v > 1 RETURN n.v AS k, count(n) AS c ORDER BY k",
            true,
        ),
    ] {
        let _ = relate_executor::take_column_fold_answers();
        assert_eq!(
            rows_with(&mut on, statement, &BTreeMap::new()),
            rows_with(&mut off, statement, &BTreeMap::new()),
            "the general path diverged: {statement}"
        );
        assert_eq!(
            relate_executor::take_column_fold_answers(),
            0,
            "the switch left the carried-column fold running: {statement}"
        );
    }
    relate_executor::set_column_fold_enabled(true);
}

/// The bucket table is bounded by the batch it folds, not the statement's
/// distinct-key count: a store of 4000 nodes with all-distinct keys folds in
/// batches whose bucket count never exceeds the batch's row count.
#[test]
fn the_column_fold_bucket_table_is_batch_bounded() {
    let _exclusive = exclusive();
    const MANY: &str = "UNWIND range(0, 3999) AS i CREATE (:K {key: i, grp: i % 7})";
    let (_dir, db) = seeded_in_groups(&[MANY], store_on());
    assert!(db.vortex_parts() >= 1);
    let mut conn = db.connect().unwrap();
    let _ = relate_executor::take_keyed_buckets_max();
    let _ = relate_executor::take_keyed_fold_ids_max();
    let answer = with_query_threads(1, || {
        rows_with(
            &mut conn,
            "MATCH (n:K) RETURN n.key AS k, count(n) AS c ORDER BY k",
            &BTreeMap::new(),
        )
    });
    let buckets = relate_executor::take_keyed_buckets_max();
    let batch = relate_executor::take_keyed_fold_ids_max();
    assert_eq!(answer.len(), 4000, "one row per distinct key");
    assert!(
        buckets > 0 && buckets <= batch,
        "the bucket table ({buckets}) stays within its batch ({batch})"
    );
}
