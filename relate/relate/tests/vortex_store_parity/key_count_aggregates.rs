//! ADR-1065's expression-operand lane: `size(keys(var))` /
//! `size(keys(properties(var)))` — the per-row property-key count — folds
//! through the pushed store fold as the carried columns' validity counts
//! plus the compact residual record's keys, with no per-row property map
//! and no per-cell read. Every aggregate kind answers identically store-on
//! and store-off over promoted columns with nulls, a residual (unpromoted)
//! key, a mixed-type key, labels carrying different key sets, a write
//! overlay and a committed delta, and `PROFILE` keeps the same operator tree
//! store-on and store-off. A child module of the parity binary, which must
//! stay its own test binary for the preview-Once rule.

use std::collections::BTreeMap;

use relate::{Connection, Database, OpenOptions};

use super::plan_shape::plan_operators;
use super::whole_column_aggregates::seeded_statements;
use super::{exclusive, store_on};

/// The store's read counters.
fn counters(db: &Database) -> relate_executor::VortexStoreCounters {
    db.vortex_store_counters()
        .expect("the store-on open carries a store")
}

/// One statement's rendered rows under `params`.
fn rows_with(
    conn: &mut Connection,
    statement: &str,
    params: &BTreeMap<String, relate::Value>,
) -> Vec<Vec<String>> {
    conn.query_with_params(statement, params.clone())
        .unwrap_or_else(|error| panic!("query failed: {statement}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// 64 `:K` nodes in 8-row groups plus 16 `:M` nodes: `key` on `:K` rows but
/// a seventh (and on no `:M` row), `grp` and `s` on `:K` only, `rare` on a
/// twelfth of the rows — unpromoted, so it stays in the compact residual
/// record — and `m`, whose values mix Int, Str and Float, on the `:M` nodes
/// (an unpromoted mixed-type key).
const SEED: [&str; 5] = [
    "UNWIND range(0, 63) AS i CREATE (:K {key: i, grp: i % 4, s: 'v' + toString(i)})",
    "MATCH (n:K) WHERE n.key % 8 = 0 SET n.rare = n.key",
    "MATCH (n:K) WHERE n.key % 7 = 0 REMOVE n.key",
    "UNWIND range(0, 15) AS i CREATE (:M {m: CASE i % 3 WHEN 0 THEN i \
     WHEN 1 THEN toString(i) ELSE toFloat(i) END})",
    "CREATE (:N {only: 1})",
];

/// A fresh store opened with `options` over [`SEED`], in 8-row row groups.
fn seeded(options: OpenOptions) -> (tempfile::TempDir, Database) {
    relate_executor::with_column_group_rows(8, || seeded_statements(&SEED, options))
}

/// The key-count statements: the two node spellings, every aggregate kind
/// over the count, a grouped fold, and the predicate perturbations (inline
/// vs clause `WHERE`, `$param` vs literal, `NOT`, a no-match bound).
fn statements() -> [(&'static str, BTreeMap<String, relate::Value>); 9] {
    let literal = BTreeMap::new();
    let param = BTreeMap::from([("lim".to_string(), relate::Value::Int(40))]);
    [
        ("MATCH (n) RETURN sum(size(keys(n))) AS v", literal.clone()),
        (
            "MATCH (n) RETURN sum(size(keys(properties(n)))) AS v",
            literal.clone(),
        ),
        (
            "MATCH (n) RETURN count(size(keys(n))) AS c, min(size(keys(n))) AS lo, \
             max(size(keys(n))) AS hi, avg(size(keys(n))) AS a",
            literal.clone(),
        ),
        (
            "MATCH (n:K) RETURN n.grp AS g, sum(size(keys(n))) AS v ORDER BY g",
            literal.clone(),
        ),
        (
            "MATCH (n) WHERE n.key > 40 RETURN sum(size(keys(n))) AS v",
            literal.clone(),
        ),
        (
            "MATCH (n WHERE n.key > 40) RETURN sum(size(keys(properties(n)))) AS v",
            literal.clone(),
        ),
        (
            "MATCH (n) WHERE n.key >= $lim RETURN sum(size(keys(n))) AS v",
            param,
        ),
        (
            "MATCH (n) WHERE NOT n.key = 5 RETURN sum(size(keys(n))) AS v",
            literal.clone(),
        ),
        (
            "MATCH (n) WHERE n.key > 1000 RETURN sum(size(keys(n))) AS v",
            literal,
        ),
    ]
}

/// The key-count fold answers every statement exactly as the store-off open,
/// reaches the pushed fold with no store point read, decodes at most one
/// typed group column per touched group per carried column, and materializes
/// no cell on the unfiltered shapes. `PROFILE` lands on the same operators
/// store-on and store-off, on the interpreter's `EagerAggregation`.
#[test]
fn key_count_aggregates_fold_and_match_store_off() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded(store_on());
    let (_off_dir, off_db) = seeded(OpenOptions::default());
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();

    // Cold, measured on the first unfiltered statement: 81 rows over eleven
    // 8-row groups, the carried columns `key`, `grp` and `s`. A whole
    // group's contiguous run reads each column's typed buffer once.
    let before = counters(&on_db);
    let _ = relate_executor::take_store_folds();
    let _ = relate_executor::take_vortex_point_reads();
    let (first, first_params) = &statements()[0];
    let cold_rows = rows_with(&mut on, first, first_params);
    let cold = counters(&on_db);
    assert_eq!(
        cold_rows,
        rows_with(&mut off, first, first_params),
        "store-on diverged: {first}"
    );
    assert!(
        relate_executor::take_store_folds() > 0,
        "the key count never reached the store fold: {first}"
    );
    assert_eq!(
        relate_executor::take_vortex_point_reads(),
        0,
        "the key count reads no point cell: {first}"
    );
    assert_eq!(
        cold.decoded_cells - before.decoded_cells,
        0,
        "the key count materializes no per-cell value: {first}"
    );
    assert!(
        cold.chunk_decodes - before.chunk_decodes <= 11 * 3,
        "one decode per touched group per carried column (eleven groups, \
         three columns), got {} on {first}",
        cold.chunk_decodes - before.chunk_decodes
    );
    assert!(
        cold.chunk_decodes - before.chunk_decodes > 0,
        "the cold key count decodes the carried columns"
    );

    for (statement, params) in statements() {
        assert_eq!(
            rows_with(&mut on, statement, &params),
            rows_with(&mut off, statement, &params),
            "store-on diverged: {statement}"
        );
        assert_eq!(
            plan_operators(&mut on, statement, &params),
            plan_operators(&mut off, statement, &params),
            "the store tier moved the key-count plan: {statement}"
        );
        assert!(
            plan_operators(&mut off, statement, &params)
                .iter()
                .any(|operator| operator == "EagerAggregation"),
            "the key count left the interpreter's aggregate operator: {statement}"
        );
    }

    // The label split: the labels grouping key is the executor's, and both
    // arms fold the same per-label key counts.
    let labels = "MATCH (n) RETURN labels(n) AS l, sum(size(keys(n))) AS v ORDER BY l";
    assert_eq!(
        rows_with(&mut on, labels, &BTreeMap::new()),
        rows_with(&mut off, labels, &BTreeMap::new()),
        "store-on diverged on the labels key count"
    );
}

/// Generated data with a mixed-type key, absent keys and residual rows
/// answers every key-count statement identically store-on and store-off,
/// inside an uncommitted write overlay too (the executor declines the fold
/// under the overlay and the per-row offers answer) and after a committed
/// delta (the store's columns are the committed base, so the fold declines
/// and the decoded fold answers).
#[test]
fn key_count_aggregates_match_store_off_over_generated_data() {
    let _exclusive = exclusive();
    const MIXED: [&str; 2] = [
        "UNWIND range(0, 47) AS i CREATE (:X {m: CASE i % 3 \
         WHEN 0 THEN i WHEN 1 THEN toString(i) ELSE toFloat(i) END, \
         g: i % 5, v: i * 2})",
        "MATCH (n:X) WHERE n.v % 4 = 0 REMOVE n.v",
    ];
    let statements = [
        "MATCH (n:X) RETURN sum(size(keys(n))) AS v",
        "MATCH (n:X) RETURN count(size(keys(n))) AS c, min(size(keys(n))) AS lo, \
         max(size(keys(n))) AS hi",
        "MATCH (n:X) RETURN n.g AS g, sum(size(keys(n))) AS v ORDER BY g",
        "MATCH (n:X) WHERE n.v IS NULL RETURN sum(size(keys(n))) AS v",
        "MATCH (n:X) WHERE n.g = 3 RETURN sum(size(keys(properties(n)))) AS v",
        "MATCH (n:X) RETURN sum(size(keys(n))) + count(n.v) AS v",
    ];
    let (_off_dir, off_db) = relate_executor::with_column_group_rows(8, || {
        seeded_statements(&MIXED, OpenOptions::default())
    });
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_statements(&MIXED, store_on()));
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    let literal = BTreeMap::new();
    for statement in statements {
        assert_eq!(
            rows_with(&mut on, statement, &literal),
            rows_with(&mut off, statement, &literal),
            "store-on diverged over generated data: {statement}"
        );
    }

    // The write overlay.
    on.begin().unwrap();
    off.begin().unwrap();
    for conn in [&mut on, &mut off] {
        conn.query("CREATE (:X {m: 1, g: 0, v: 1000})").unwrap();
        conn.query("MATCH (n:X) WHERE n.g = 1 SET n.v = 7").unwrap();
        conn.query("MATCH (n:X) WHERE n.g = 2 REMOVE n.v").unwrap();
    }
    for statement in statements {
        assert_eq!(
            rows_with(&mut on, statement, &literal),
            rows_with(&mut off, statement, &literal),
            "the overlay diverged store-on: {statement}"
        );
    }
    on.rollback().unwrap();
    off.rollback().unwrap();

    // A committed delta.
    for conn in [&mut on, &mut off] {
        conn.query("MATCH (n:X) WHERE n.g = 4 SET n.v = -1")
            .unwrap();
        conn.query("CREATE (:X {m: 'tail', g: 9, v: 1})").unwrap();
    }
    for statement in statements {
        assert_eq!(
            rows_with(&mut on, statement, &literal),
            rows_with(&mut off, statement, &literal),
            "the committed delta diverged store-on: {statement}"
        );
    }
}
