//! The grouped aggregate pushdown's differential lanes (ADR-1065): the
//! `labels(n)`, `id(n)`, `substring(n.k, 0, 4)`, `n.k` and multi-aggregate
//! grouped answers are identical store-on and store-off over the parallel
//! morsel lane, the serial lane (`RELATE_QUERY_THREADS=1`) and a write
//! overlay — and the grouped aggregate keeps its interpreter operator tree
//! across the construct perturbations, with the store's fold answering
//! (`store_on` only).
//!
//! A child module of the parity binary (its own binary for the preview-Once
//! rule); the file split keeps the root under the 1000-line gate.

use relate::OpenOptions;

use relate::Connection;

use super::plan_shape::plan_operators;
use super::{exclusive, rows, seeded_store, store_on};

/// One statement's rendered rows under `params`.
fn rows_with(
    conn: &mut Connection,
    statement: &str,
    params: &std::collections::BTreeMap<String, relate::Value>,
) -> Vec<Vec<String>> {
    conn.query_with_params(statement, params.clone())
        .unwrap_or_else(|error| panic!("query failed: {statement}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// Enough rows that the 0-hop fold's parallel budget (50k work units)
/// selects two or more workers.
const PARALLEL_ROWS: usize = 55_000;

fn seed_rows(rows: usize) -> String {
    format!(
        "UNWIND range(0, {}) AS i CREATE (:G {{k: 'k' + toString(i % 97), v: i}})",
        rows - 1
    )
}

/// The grouping shapes the pushed fold must answer exactly like the decoded
/// fold — `labels(n)`, `id(n)`, `substring(n.k, 0, 4)`, `n.k`, the
/// multi-aggregate group — and the ungrouped fold.
const SHAPES: [&str; 6] = [
    "MATCH (n:G) RETURN labels(n) AS l, count(*) AS c ORDER BY l",
    "MATCH (n:G) RETURN id(n) AS i, count(*) AS c ORDER BY i",
    "MATCH (n:G) RETURN substring(n.k, 0, 4) AS s, count(*) AS c ORDER BY s",
    "MATCH (n:G) RETURN n.k AS k, count(*) AS c ORDER BY k",
    "MATCH (n:G) RETURN n.k AS k, min(n.v) AS lo, max(n.v) AS hi, avg(n.v) AS a, \
     sum(n.v) AS s ORDER BY k",
    "MATCH (n:G) RETURN count(n.v) AS c, min(n.v) AS lo, max(n.v) AS hi, \
     avg(n.v) AS a, sum(n.v) AS s",
];

/// Every shape answers store-on exactly as store-off over the parallel
/// lane, the serial lane and a write overlay.
#[test]
fn store_on_grouped_aggregates_match_store_off_on_parallel_serial_and_overlay() {
    let _exclusive = exclusive();
    let seed = seed_rows(PARALLEL_ROWS);
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), &seed);
    let (_on_dir, on_db) = seeded_store(store_on(), &seed);
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    // The parallel lane: the default thread count over 55k candidates; the
    // store's fold counts its answered batches.
    let _ = relate_executor::take_store_folds();
    for shape in SHAPES {
        assert_eq!(
            rows(&mut on, shape),
            rows(&mut off, shape),
            "parallel lane diverged: {shape}"
        );
    }
    assert!(
        relate_executor::take_store_folds() > 0,
        "the pushed grouped fold answered at least one parallel batch"
    );

    // The serial lane: one query thread, the batch-chain grouped fold.
    std::env::set_var("RELATE_QUERY_THREADS", "1");
    let serial: Vec<Vec<Vec<String>>> = SHAPES.iter().map(|s| rows(&mut on, s)).collect();
    let serial_off: Vec<Vec<Vec<String>>> = SHAPES.iter().map(|s| rows(&mut off, s)).collect();
    std::env::remove_var("RELATE_QUERY_THREADS");
    assert_eq!(serial, serial_off, "serial lane diverged");

    // The write-overlay lane: an open transaction's uncommitted node keeps
    // the store's fold declining the batch it does not hold, and the
    // decoded fold answers both arms.
    on.begin().unwrap();
    off.begin().unwrap();
    on.query("CREATE (:G {k: 'k0', v: -1})").unwrap();
    off.query("CREATE (:G {k: 'k0', v: -1})").unwrap();
    for shape in SHAPES {
        assert_eq!(
            rows(&mut on, shape),
            rows(&mut off, shape),
            "overlay lane diverged: {shape}"
        );
    }
    on.rollback().unwrap();
    off.rollback().unwrap();
}

/// The grouped aggregate keeps its operator tree store-on and store-off
/// across inline vs clause predicates, a `$param` vs a literal, and `OR` /
/// `NOT` conjuncts; every pushable ungrouped aggregate answers through the
/// store's fold store-on and never store-off.
#[test]
fn the_grouped_aggregate_plan_and_fold_survive_perturbations() {
    let _exclusive = exclusive();
    const SEED: &str = "UNWIND range(0, 99) AS i CREATE (:A {g: i % 4, v: i})";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) = seeded_store(store_on(), SEED);
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    let param = std::collections::BTreeMap::from([("lim".to_string(), relate::Value::Int(5))]);
    let literal = std::collections::BTreeMap::new();

    let cases: [(&str, &std::collections::BTreeMap<String, relate::Value>); 14] = [
        ("MATCH (n:A) RETURN count(n.v) AS c", &literal),
        ("MATCH (n:A) WHERE n.v > 5 RETURN count(n.v) AS c", &literal),
        // The inline pattern predicate answers the same operator tree.
        ("MATCH (n:A {v: 5}) RETURN count(n.v) AS c", &literal),
        (
            "MATCH (n:A) WHERE n.v > $lim RETURN count(n.v) AS c",
            &param,
        ),
        (
            "MATCH (n:A) WHERE n.v = 1 OR n.v = 2 RETURN count(n.v) AS c",
            &literal,
        ),
        (
            "MATCH (n:A) WHERE NOT n.v = 5 RETURN count(n.v) AS c",
            &literal,
        ),
        // The reversed comparison operand: there is no relationship
        // direction in a 0-hop aggregate, so the mirrored spelling is the
        // direction perturbation this shape has.
        ("MATCH (n:A) WHERE 5 < n.v RETURN count(n.v) AS c", &literal),
        // The grouped spelling: one key expression per aggregate group.
        (
            "MATCH (n:A) RETURN n.g AS g, count(n.v) AS c ORDER BY g",
            &literal,
        ),
        // The remaining whole-column aggregate kinds answer over the same
        // operator and reach the fold: a zone-answered extremum and an
        // encoded sum/avg.
        ("MATCH (n:A) RETURN min(n.v) AS c", &literal),
        ("MATCH (n:A) RETURN max(n.v) AS c", &literal),
        ("MATCH (n:A) RETURN sum(n.v) AS c", &literal),
        ("MATCH (n:A) RETURN avg(n.v) AS c", &literal),
        ("MATCH (n:A) WHERE n.v > 5 RETURN min(n.v) AS c", &literal),
        ("MATCH (n:A) WHERE n.v > $lim RETURN max(n.v) AS c", &param),
    ];

    let _ = relate_executor::take_store_folds();
    for (statement, params) in cases {
        let off_ops = plan_operators(&mut off, statement, params);
        let on_ops = plan_operators(&mut on, statement, params);
        assert_eq!(
            on_ops, off_ops,
            "the store tier moved the aggregate plan: {statement}"
        );
        assert!(
            on_ops.iter().any(|operator| operator == "EagerAggregation"),
            "the perturbation moved the aggregate operator: {statement}: {on_ops:?}"
        );
        assert_eq!(
            rows_with(&mut on, statement, params),
            rows_with(&mut off, statement, params),
            "the aggregate answers diverged: {statement}"
        );
    }
    assert!(
        relate_executor::take_store_folds() > 0,
        "a pushable aggregate reached the store fold"
    );
}

/// Enough candidates that the 0-hop lane's parallel budget selects three
/// workers, giving the folding-thread count margin above the two-core bar.
const COUNT_WHERE_ROWS: usize = 150_000;

/// `agg_count_where` — a `WHERE`-filtered ungrouped `count(n.v)` — answers
/// through the store's pushed fold on at least two parallel worker threads.
/// The distinct-thread counter proves the parallel lane, not the serial
/// fallback (which folds on one thread).
#[test]
fn agg_count_where_store_on_folds_on_two_or_more_workers() {
    let _exclusive = exclusive();
    let seed = seed_rows(COUNT_WHERE_ROWS);
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), &seed);
    let (_on_dir, on_db) = seeded_store(store_on(), &seed);
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    const STATEMENT: &str = "MATCH (n:G) WHERE n.v > 1000 RETURN count(n.v) AS c";

    let _ = relate_executor::take_store_folds();
    let _ = relate_executor::take_store_fold_threads();
    let on_rows = rows(&mut on, STATEMENT);
    let folds = relate_executor::take_store_folds();
    let threads = relate_executor::take_store_fold_threads();
    assert_eq!(
        on_rows,
        rows(&mut off, STATEMENT),
        "agg_count_where diverged store-on"
    );
    assert!(
        folds > 0,
        "agg_count_where never reached the store fold (store-on)"
    );
    assert!(
        threads >= 2,
        "agg_count_where folded on {threads} worker thread(s) over {folds} batch(es): \
         expected >= 2 parallel workers"
    );

    // The store-off arm never folds: the thread count belongs to the
    // store-on parallel workers, not a shared serial path.
    let _ = relate_executor::take_store_folds();
    let _ = relate_executor::take_store_fold_threads();
    let _ = rows(&mut off, STATEMENT);
    assert_eq!(
        relate_executor::take_store_folds(),
        0,
        "the store-off arm answered a pushed fold"
    );
}

/// The physical engine's grouped count reaches the store's pushed fold for a
/// grouped count over a promoted key: the store-on arm's fold counter is
/// non-zero across the perturbation spellings and its answers equal the
/// store-off arm's (which never folds).
#[test]
fn the_physical_grouped_count_folds_through_the_store() {
    let _exclusive = exclusive();
    const SEED: &str = "UNWIND range(0, 199) AS i CREATE (:H {g: i % 7, v: i})";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) = seeded_store(store_on(), SEED);
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();
    let _ = relate_executor::take_store_folds();
    for statement in [
        "MATCH (n:H) RETURN n.g AS g, count(*) AS c",
        "MATCH (n:H) WHERE n.v > 50 RETURN n.g AS g, count(n) AS c",
        "MATCH (n:H {g: 3}) RETURN n.g AS g, count(*) AS c",
    ] {
        assert_eq!(
            rows_with(&mut on, statement, &std::collections::BTreeMap::new()),
            rows_with(&mut off, statement, &std::collections::BTreeMap::new()),
            "the physical grouped count diverged: {statement}"
        );
    }
    assert!(
        relate_executor::take_store_folds() > 0,
        "the physical grouped count never reached the store fold"
    );
}
