//! ADR-1065's store-on end-to-end parity: a parquet-wide restore reopened
//! with the vortex-store opt-in answers every step of a write / commit /
//! abort / older-timestamp / WAL-replay lane exactly as the store-off open,
//! a write transaction's own uncommitted promoted writes are never shadowed
//! by the restored parts, and a seeded randomized predicate lane agrees on
//! 500+ generated filters over Int, Float (NaN included) and Utf8 keys.
//!
//! A file of its own, not the shared integration binary: the store-off
//! oracle is a second open in the same process, and `RELATE_PREVIEW` is read
//! once per open — a sibling test setting it store-on would silently make
//! both sides store-on (the preview-Once rule in
//! `docs/testing/test-binaries.md`).

#![cfg(feature = "vortex-store")]
#[path = "vortex_store_parity/aggregate_pushdown.rs"]
mod aggregate_pushdown;
#[path = "vortex_store_parity/batch_projection.rs"]
mod batch_projection;
#[path = "vortex_store_parity/column_key_fold.rs"]
mod column_key_fold;
#[path = "vortex_store_parity/key_count_aggregates.rs"]
mod key_count_aggregates;
#[path = "vortex_store_parity/memory_bound.rs"]
mod memory_bound;
#[path = "vortex_store_parity/plan_shape.rs"]
mod plan_shape;
#[path = "vortex_store_parity/profile_counters.rs"]
mod profile_counters;
#[path = "vortex_store_parity/scan_grouped.rs"]
mod scan_grouped;
#[path = "vortex_store_parity/scan_shapes.rs"]
mod scan_shapes;
#[path = "vortex_store_parity/whole_column_aggregates.rs"]
mod whole_column_aggregates;
use std::collections::BTreeMap;

use relate::{Connection, Database, OpenOptions};
use relate_model::EntityKind;
use relate_test_support::rng::Rng;

/// The store's read counters are process-wide atomics (the `test-hooks`
/// seam), so a sibling test's reads would land inside another test's
/// measurement window. Every test in this binary takes this one lock, which
/// makes the counter assertions exact instead of scheduler-dependent.
pub(crate) fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn store_on() -> OpenOptions {
    OpenOptions {
        vortex_store: true,
        ..Default::default()
    }
}

/// One result's cells rendered through their Display form. NaN renders
/// `NaN`, so the comparison is exact where `Value`'s own `PartialEq` is not
/// (NaN != NaN).
fn rows(conn: &mut Connection, cypher: &str) -> Vec<Vec<String>> {
    conn.query(cypher)
        .unwrap_or_else(|error| panic!("query failed: {cypher}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// One statement's rendered rows under `params` — the same Display form as
/// [`rows`].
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

/// The store's read counters.
fn counters(db: &Database) -> relate_executor::VortexStoreCounters {
    db.vortex_store_counters()
        .expect("the store-on open carries a store")
}

/// The probe shapes a store tier can change: a WHERE filter, a full RETURN
/// projection, the ungrouped aggregate folds, and the grouped folds over the
/// promoted Int, Float and Utf8 keys.
const PROBES: [(&str, &str); 4] = [
    (
        "where",
        "MATCH (n:N) WHERE n.i >= 20 AND n.s <> 'skip' RETURN id(n) AS id ORDER BY id(n)",
    ),
    (
        "return",
        "MATCH (n:N) RETURN id(n) AS id, n.i AS i, n.f AS f, n.s AS s ORDER BY id(n)",
    ),
    (
        "aggregates",
        "MATCH (n:N) RETURN count(n) AS n, count(n.i) AS ci, sum(n.i) AS si, \
         min(n.i) AS lo, max(n.i) AS hi",
    ),
    (
        "grouped",
        "MATCH (n:N) RETURN n.s AS s, count(*) AS c, count(n.i) AS ci, sum(n.i) AS si, \
         min(n.i) AS lo, max(n.i) AS hi, min(n.f) AS flo, max(n.f) AS fhi ORDER BY s",
    ),
];

/// One probe's name and its rendered rows.
type Probe = (&'static str, Vec<Vec<String>>);

/// One step's name and the three probes taken there.
type Step = (&'static str, Vec<Probe>);

fn probe(conn: &mut Connection) -> Vec<Probe> {
    PROBES
        .iter()
        .map(|(name, cypher)| (*name, rows(conn, cypher)))
        .collect()
}

/// One lane's captured steps plus the column-source part counts that make
/// the store tier visible to the assertions.
struct Lane {
    steps: Vec<Step>,
    parts_on_reopen: usize,
    parts_on_replay: usize,
}

const SEED: &str = "CREATE (:N {i: 10, f: 1.5, s: 'alpha'}), \
                           (:N {i: 20, f: 2.5, s: 'beta'}), \
                           (:N {i: 30, f: 3.5, s: 'gamma'}), \
                           (:N {i: 40, f: 4.5, s: 'skip'}), \
                           (:N {i: 50, f: 5.5, s: 'alpha'}), \
                           (:N {i: 60, f: 6.5, s: 'delta'})";

/// The whole lane over one fresh store: seed, checkpoint, reopen with
/// `options`, write/commit, abort, read at an older timestamp, checkpoint,
/// a WAL-only write, reopen, replay.
fn lane(options: OpenOptions) -> Lane {
    // The checkpoint's parquet-wide node part is what every later open
    // restores from.
    let (dir, db) = seeded_store(options.clone(), SEED);
    let uri = dir.path().to_str().unwrap().to_string();
    let parts_on_reopen = db.vortex_parts();
    let mut conn = db.connect().unwrap();
    let mut steps = vec![("reopen", probe(&mut conn))];

    // Commit: a create, a property update and a delete.
    conn.query("CREATE (:N {i: 80, f: 8.5, s: 'eps'})").unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31, n.s = 'changed'")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 40 DETACH DELETE n")
        .unwrap();
    let committed = probe(&mut conn);
    steps.push(("committed", committed.clone()));

    // Abort: the explicit transaction's writes roll back, so every probe
    // answers the committed state.
    conn.begin().unwrap();
    conn.query("CREATE (:N {i: 999, f: 9.5, s: 'ghost'})")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 10 SET n.i = -10")
        .unwrap();
    conn.rollback().unwrap();
    let aborted = probe(&mut conn);
    assert_eq!(
        aborted, committed,
        "an aborted write leaves every probe at the committed state"
    );
    steps.push(("aborted", aborted));

    // Older timestamp: the reader pins a snapshot, another connection
    // commits newer values, and the pinned reads must still answer the
    // pinned state.
    let mut pinned = db.connect().unwrap();
    pinned.begin().unwrap();
    let pinned_before = probe(&mut pinned);
    assert_eq!(
        pinned_before, committed,
        "the pinned transaction starts at the committed state"
    );
    conn.query("MATCH (n:N) WHERE n.i = 50 SET n.i = 500")
        .unwrap();
    conn.query("CREATE (:N {i: 90, f: 9.0, s: 'zeta'})")
        .unwrap();
    let pinned_after = probe(&mut pinned);
    assert_eq!(
        pinned_after, pinned_before,
        "a pinned read cannot see a newer commit"
    );
    pinned.rollback().unwrap();
    drop(pinned);
    steps.push(("pinned_old_ts", pinned_after));
    let current = probe(&mut conn);
    assert_ne!(
        current, committed,
        "the newer commit is visible to a fresh read"
    );
    steps.push(("after_newer_commit", current));

    // WAL replay: checkpoint the committed state, write above the
    // checkpoint floor, reopen and replay.
    db.checkpoint().unwrap();
    conn.query("CREATE (:N {i: 95, f: 9.5, s: 'wal'})").unwrap();
    drop(conn);
    drop(db);

    let db = Database::open_with(&uri, options).unwrap();
    let parts_on_replay = db.vortex_parts();
    let mut conn = db.connect().unwrap();
    let replayed = probe(&mut conn);
    assert_eq!(
        rows(&mut conn, "MATCH (n:N) WHERE n.i = 95 RETURN count(n) AS c"),
        vec![vec!["1".to_string()]],
        "the WAL-only row replays on reopen"
    );
    steps.push(("replayed", replayed));

    Lane {
        steps,
        parts_on_reopen,
        parts_on_replay,
    }
}

/// Run `statement` on both connections and assert the same rendered rows.
fn both_rows(off: &mut Connection, on: &mut Connection, statement: &str) -> Vec<Vec<String>> {
    let expected = rows(off, statement);
    let actual = rows(on, statement);
    assert_eq!(actual, expected, "store-on diverges on: {statement}");
    actual
}

/// The record-replacement parity lane (ADR-1065): the promoted keys are
/// stripped from the compact records and answered by the store, so every
/// whole-row read shape — `RETURN n`, `properties(n)`, `keys(n)`, `n{.*}` —
/// and the writes that change a promoted key (SET, REMOVE), a DELETE, and the
/// checkpoint's export answer identically store-on and store-off.
#[test]
fn store_on_record_replacement_matches_store_off() {
    let _exclusive = exclusive();
    let (off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (on_dir, on) = seeded_store(store_on(), SEED);
    assert!(on.vortex_parts() >= 1, "the store-on side has a source");

    const READS: [&str; 3] = [
        "MATCH (n:N) RETURN id(n) AS id, n AS node ORDER BY id(n)",
        "MATCH (n:N) RETURN id(n) AS id, properties(n) AS props, keys(n) AS keys ORDER BY id(n)",
        "MATCH (n:N) RETURN id(n) AS id, n{.*} AS map ORDER BY id(n)",
    ];
    {
        let mut off_conn = off.connect().unwrap();
        let mut on_conn = on.connect().unwrap();

        for statement in READS {
            both_rows(&mut off_conn, &mut on_conn, statement);
        }

        // SET on a promoted key.
        for conn in [&mut off_conn, &mut on_conn] {
            conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31, n.s = 'changed'")
                .unwrap();
        }
        for statement in READS {
            both_rows(&mut off_conn, &mut on_conn, statement);
        }

        // REMOVE a promoted key.
        for conn in [&mut off_conn, &mut on_conn] {
            conn.query("MATCH (n:N) WHERE n.i = 10 REMOVE n.f").unwrap();
        }
        for statement in READS {
            both_rows(&mut off_conn, &mut on_conn, statement);
        }

        // DELETE a node.
        for conn in [&mut off_conn, &mut on_conn] {
            conn.query("MATCH (n:N) WHERE n.i = 60 DETACH DELETE n")
                .unwrap();
        }
        for statement in READS {
            both_rows(&mut off_conn, &mut on_conn, statement);
        }

        // Export: both checkpoints dump the same rows. A store-off reopen of
        // each proves the store-on writer carried the promoted values.
        off.checkpoint().unwrap();
        on.checkpoint().unwrap();
    }
    let off_uri = off_dir.path().to_str().unwrap().to_string();
    let on_uri = on_dir.path().to_str().unwrap().to_string();
    drop(off);
    drop(on);
    let off_re = Database::open_with(&off_uri, OpenOptions::default()).unwrap();
    let on_re = Database::open_with(&on_uri, OpenOptions::default()).unwrap();
    let dump = "MATCH (n:N) RETURN id(n) AS id, n AS node ORDER BY id(n)";
    let expected = rows(&mut off_re.connect().unwrap(), dump);
    let actual = rows(&mut on_re.connect().unwrap(), dump);
    assert_eq!(actual, expected, "the checkpoint export diverges store-on");
}

/// ADR-0864: the counts are fed from the full logical row at install, so a
/// store-on reopen keeps the promoted column set — a second checkpoint still
/// promotes the same columns, and the counts equal the store-off oracle's.
#[test]
fn store_on_promoted_columns_survive_a_second_checkpoint() {
    let _exclusive = exclusive();
    let (_off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (on_dir, on) = seeded_store(store_on(), SEED);
    assert!(on.vortex_parts() >= 1, "the store-on open has a source");

    let ids = [0i64, 1, 2, 3, 4, 5];
    let promoted = ["i", "f", "s"];
    let served = |db: &Database| {
        db.vortex_read_rows(&ids, &promoted)
            .unwrap()
            .expect("the store serves its snapshot")
    };
    assert!(
        served(&on).iter().all(|(served, _)| *served),
        "the first checkpoint promotes every key"
    );
    assert_eq!(
        on.global_property_counts(EntityKind::Node),
        off.global_property_counts(EntityKind::Node),
        "a store-on reopen counts the full logical row"
    );

    // A second checkpoint from the store-on open: the counts drove the same
    // promotion, so the reopen still serves every promoted key.
    on.checkpoint().unwrap();
    let uri = on_dir.path().to_str().unwrap().to_string();
    drop(on);
    let again = Database::open_with(&uri, store_on()).unwrap();
    assert!(
        again.vortex_parts() >= 1,
        "the second checkpoint still promotes the columns"
    );
    assert!(
        served(&again).iter().all(|(served, _)| *served),
        "the second checkpoint still carries every promoted key"
    );
    assert_eq!(
        again.global_property_counts(EntityKind::Node),
        off.global_property_counts(EntityKind::Node),
        "the counts stay the store-off counts across a re-checkpoint"
    );
}

/// `labels(n)` answers the compact record's label lists with the store on:
/// multi-label nodes, a bare node and a label shared across nodes all render
/// identically, after a write adds and removes labels too.
#[test]
fn store_on_labels_match_store_off() {
    let _exclusive = exclusive();
    const SEED: &str = "CREATE (:A {i: 1}), (:A:B {i: 2}), (:A:B:C {i: 3}), \
                        (:B {i: 4}), (:C {i: 5}), ({i: 6})";
    let (_off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on) = seeded_store(store_on(), SEED);
    assert!(on.vortex_parts() >= 1, "the store-on side has a source");
    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    let probes = [
        "MATCH (n) RETURN id(n) AS id, labels(n) AS l ORDER BY id",
        "MATCH (n) RETURN labels(n) AS l, count(*) AS c ORDER BY l",
        "MATCH (n:A) RETURN id(n) AS id, labels(n) AS l ORDER BY id",
        "MATCH (n) WHERE size(labels(n)) > 1 RETURN id(n) AS id ORDER BY id",
    ];
    for statement in probes {
        both_rows(&mut off_conn, &mut on_conn, statement);
    }

    // A write that adds a label to one row and removes another's only label.
    for conn in [&mut off_conn, &mut on_conn] {
        conn.query("MATCH (n:B) WHERE n.i = 4 SET n:D").unwrap();
        conn.query("MATCH (n:C) WHERE n.i = 5 REMOVE n:C").unwrap();
    }
    for statement in probes {
        both_rows(&mut off_conn, &mut on_conn, statement);
    }
}

/// A store-on reopen answers the write, commit, abort, older-timestamp and
/// WAL-replay lane exactly as the store-off reopen, at every step.
#[test]
fn store_on_parity_lifecycle_matches_store_off() {
    let _exclusive = exclusive();
    let off = lane(OpenOptions::default());
    let on = lane(store_on());

    assert_eq!(
        off.parts_on_reopen, 0,
        "the store-off open attaches no source"
    );
    assert_eq!(
        off.parts_on_replay, 0,
        "the store-off reopen attaches no source"
    );
    assert!(
        on.parts_on_reopen >= 1,
        "the store-on open restores the parquet-wide part"
    );
    assert!(
        on.parts_on_replay >= 1,
        "the store-on reopen restores the checkpointed part"
    );

    for ((step, on_steps), (_, off_steps)) in on.steps.iter().zip(&off.steps) {
        assert_eq!(
            on_steps, off_steps,
            "step `{step}` answers differently with the store on"
        );
    }
    assert_eq!(on.steps.len(), off.steps.len());
}

/// What the generated predicate set covered, so the fuzz cannot drift into
/// one shape and still pass.
#[derive(Default)]
struct Coverage {
    comparisons: usize,
    in_list: usize,
    is_null: usize,
    and: usize,
    or: usize,
    not: usize,
    int_key: usize,
    float_key: usize,
    utf8_key: usize,
    bool_key: usize,
    nan_literal: usize,
}

const COMPARISONS: [&str; 6] = ["<", "<=", ">", ">=", "=", "<>"];

fn leaf(rng: &mut Rng, coverage: &mut Coverage) -> String {
    match rng.below(6) {
        0 => {
            coverage.comparisons += 1;
            coverage.int_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&["-5", "0", "3", "7", "12", "31", "null"]);
            format!("n.i {op} {literal}")
        }
        1 => {
            coverage.comparisons += 1;
            coverage.float_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&[
                "-2.5", "0.0", "1.0", "3.5", "8.5", "nan", "inf", "-inf", "null",
            ]);
            if *literal == "nan" {
                coverage.nan_literal += 1;
            }
            format!("n.f {op} {literal}")
        }
        2 => {
            coverage.comparisons += 1;
            coverage.utf8_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&["'alpha'", "'beta'", "'gamma'", "'skip'", "'zzz'", "null"]);
            format!("n.s {op} {literal}")
        }
        3 => {
            coverage.in_list += 1;
            match rng.below(3) {
                0 => {
                    coverage.int_key += 1;
                    format!(
                        "n.i IN [{}]",
                        rng.pick(&["-5, 0, 7", "3, 31, 60", "12, 90"])
                    )
                }
                1 => {
                    coverage.float_key += 1;
                    if rng.next_u64().is_multiple_of(2) {
                        coverage.nan_literal += 1;
                        format!("n.f IN [{}, nan]", rng.pick(&["0.0", "1.0, 8.5", "-2.5"]))
                    } else {
                        format!("n.f IN [{}, inf]", rng.pick(&["0.0", "3.5, 9.0"]))
                    }
                }
                _ => {
                    coverage.utf8_key += 1;
                    format!(
                        "n.s IN [{}]",
                        rng.pick(&["'alpha', 'beta'", "'gamma', 'skip'", "'wal', 'zeta'"])
                    )
                }
            }
        }
        4 => {
            coverage.comparisons += 1;
            coverage.bool_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&["true", "false", "null"]);
            format!("n.b {op} {literal}")
        }
        _ => {
            coverage.is_null += 1;
            let key = rng.pick(&["i", "f", "s", "b"]);
            match *key {
                "i" => coverage.int_key += 1,
                "f" => coverage.float_key += 1,
                "b" => coverage.bool_key += 1,
                _ => coverage.utf8_key += 1,
            }
            if rng.next_u64().is_multiple_of(2) {
                format!("n.{key} IS NULL")
            } else {
                format!("NOT (n.{key} IS NULL)")
            }
        }
    }
}

fn predicate(rng: &mut Rng, coverage: &mut Coverage) -> String {
    match rng.below(3) {
        0 => {
            coverage.not += 1;
            format!("NOT ({})", leaf(rng, coverage))
        }
        1 => {
            coverage.and += 1;
            format!("({}) AND ({})", leaf(rng, coverage), leaf(rng, coverage))
        }
        _ => {
            coverage.or += 1;
            format!("({}) OR ({})", leaf(rng, coverage), leaf(rng, coverage))
        }
    }
}

/// Build one store's fuzz graph: Int, Float (NaN and infinities included),
/// Utf8 and Bool keys, with the key absent on some nodes so IS NULL has both
/// answers.
const FUZZ_SEED: &str = "CREATE (:F {i: 0, f: 0.5, s: 'alpha', b: true}), \
                                (:F {i: -5, f: nan, s: 'beta', b: false}), \
                                (:F {i: 3, f: inf, s: 'gamma', b: true}), \
                                (:F {i: 7, f: -2.5, s: 'skip'}), \
                                (:F {i: 12, f: 3.5, s: 'delta', b: false}), \
                                (:F {i: 31, f: 8.5, s: 'alpha', b: true}), \
                                (:F {f: 1.0, s: 'beta', b: false}), \
                                (:F {i: 60, s: 'epsilon', b: true}), \
                                (:F {i: -11, f: -inf, b: false}), \
                                (:F {f: nan, b: true}), \
                                (:F {i: 3, f: 0.0, s: 'alpha'}), \
                                (:F {i: 7, f: 3.5, s: 'gamma', b: true}), \
                                (:F {i: 90, f: 9.0, s: 'wal', b: false}), \
                                (:F {s: 'skip', b: false}), \
                                (:F {i: 12, f: -2.5, s: 'beta', b: true}), \
                                (:F {i: -5, f: 8.5, s: 'delta'})";

/// A fresh store opened with `options` after seeding `seed` and
/// checkpointing it: the reopen restores the checkpoint's parquet-wide part
/// under the store tier. The temp dir owns the files — drop it last.
fn seeded_store(options: OpenOptions, seed: &str) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open_with(&uri, options.clone()).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query(seed).unwrap();
        db.checkpoint().unwrap();
    }
    let db = Database::open_with(&uri, options).unwrap();
    (dir, db)
}

/// A fresh store opened with `options`, seeded by `statements` (run in
/// order) and checkpointed: the reopen restores the checkpoint's parquet-wide
/// part under the store tier. The temp dir owns the files — drop it last.
fn seeded_statements(statements: &[&str], options: OpenOptions) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open_with(&uri, options.clone()).unwrap();
        let mut conn = db.connect().unwrap();
        for statement in statements {
            conn.query(statement).unwrap();
        }
        db.checkpoint().unwrap();
    }
    let db = Database::open_with(&uri, options).unwrap();
    (dir, db)
}

/// [`seeded_statements`] with the fixture sealed into 8-row row groups, so a
/// small seed spans several groups.
fn seeded_in_groups(statements: &[&str], options: OpenOptions) -> (tempfile::TempDir, Database) {
    relate_executor::with_column_group_rows(8, || seeded_statements(statements, options))
}

/// 600 seeded predicates over Int, Float (NaN included), Utf8 and Bool keys,
/// generated from comparisons, IN, IS NULL, AND, OR and NOT, answer
/// identically store-on and store-off.
#[test]
fn store_on_fuzz_predicates_match_store_off() {
    let _exclusive = exclusive();
    let (_off_dir, off) = seeded_store(OpenOptions::default(), FUZZ_SEED);
    let (_on_dir, on) = seeded_store(store_on(), FUZZ_SEED);
    assert_eq!(off.vortex_parts(), 0, "the store-off oracle has no source");
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );

    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();
    let mut rng = Rng(0x5EED_CAFE_F00D_1234);
    let mut coverage = Coverage::default();

    const PREDICATES: usize = 600;
    for _ in 0..PREDICATES {
        let pred = predicate(&mut rng, &mut coverage);
        let statement = format!("MATCH (n:F) WHERE {pred} RETURN id(n) AS id ORDER BY id(n)");
        assert_eq!(
            rows(&mut on_conn, &statement),
            rows(&mut off_conn, &statement),
            "predicate `{pred}` diverged"
        );
    }

    let covered = coverage.comparisons
        + coverage.in_list
        + coverage.is_null
        + coverage.and
        + coverage.or
        + coverage.not;
    assert!(
        covered >= 500,
        "the fuzz ran {PREDICATES} predicates with {covered} covered forms"
    );
    assert!(
        coverage.comparisons > 0
            && coverage.in_list > 0
            && coverage.is_null > 0
            && coverage.and > 0
            && coverage.or > 0
            && coverage.not > 0,
        "every predicate form must appear: comparisons {}, IN {}, IS NULL {}, AND {}, OR {}, NOT {}",
        coverage.comparisons,
        coverage.in_list,
        coverage.is_null,
        coverage.and,
        coverage.or,
        coverage.not
    );
    assert!(
        coverage.int_key > 0
            && coverage.float_key > 0
            && coverage.utf8_key > 0
            && coverage.bool_key > 0,
        "every key type must appear: Int {}, Float {}, Utf8 {}, Bool {}",
        coverage.int_key,
        coverage.float_key,
        coverage.utf8_key,
        coverage.bool_key
    );
    assert!(coverage.nan_literal > 0, "a NaN literal must be exercised");
}

/// The grouped folds over the promoted keys — count, sum, min and max over
/// Int (NaN-free) and Float (NaN and infinities included) columns, grouped by
/// the Utf8 key, with absent keys — answer identically store-on and store-off.
#[test]
fn store_on_grouped_aggregates_match_store_off() {
    let _exclusive = exclusive();
    let (_off_dir, off) = seeded_store(OpenOptions::default(), FUZZ_SEED);
    let (_on_dir, on) = seeded_store(store_on(), FUZZ_SEED);
    assert!(on.vortex_parts() >= 1, "the store-on side has a source");
    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    let queries = [
        "MATCH (n:F) RETURN n.s AS g, count(*) AS c, count(n.i) AS ci, sum(n.i) AS si, \
         min(n.i) AS lo, max(n.i) AS hi ORDER BY g",
        "MATCH (n:F) WHERE n.i > -6 RETURN n.s AS g, count(n.i) AS c, sum(n.f) AS s, \
         min(n.f) AS lo, max(n.f) AS hi ORDER BY g",
        "MATCH (n:F) RETURN count(*) AS c, count(n.i) AS ci, count(n.f) AS cf, \
         count(n.s) AS cs, sum(n.i) AS si, min(n.f) AS flo, max(n.f) AS fhi",
        "MATCH (n:F) RETURN n.i AS g, count(*) AS c, min(n.s) AS lo, max(n.s) AS hi ORDER BY g",
    ];
    for query in queries {
        assert_eq!(
            rows(&mut on_conn, query),
            rows(&mut off_conn, query),
            "grouped aggregate diverged with the store on: {query}"
        );
    }
}

/// A key holding several promoted types (`k` Int, String and Float across the
/// population) stays residual: every comparison, the null checks and the
/// grouped folds over it answer identically store-on and store-off.
#[test]
fn store_on_mixed_type_key_matches_store_off() {
    let _exclusive = exclusive();
    const MIXED: &str = "CREATE (:M {k: 1, s: 'a'}), (:M {k: 'two', s: 'b'}), \
                         (:M {k: 3, s: 'c'}), (:M {s: 'd'}), (:M {k: 2.5, s: 'e'}), \
                         (:M {k: 'four', s: 'a'})";
    let (_off_dir, off) = seeded_store(OpenOptions::default(), MIXED);
    let (_on_dir, on) = seeded_store(store_on(), MIXED);
    assert!(on.vortex_parts() >= 1, "the store-on side has a source");
    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    let queries = [
        "MATCH (m:M) WHERE m.k = 'two' RETURN id(m) AS id ORDER BY id",
        "MATCH (m:M) WHERE m.k > 1 RETURN id(m) AS id ORDER BY id",
        "MATCH (m:M) WHERE m.k IS NULL RETURN id(m) AS id ORDER BY id",
        "MATCH (m:M) WHERE m.k IS NOT NULL RETURN id(m) AS id ORDER BY id",
        "MATCH (m:M) RETURN count(m.k) AS ci, count(*) AS all, min(m.k) AS lo, max(m.k) AS hi",
        "MATCH (m:M) RETURN m.s AS g, count(m.k) AS c, min(m.k) AS lo, max(m.k) AS hi ORDER BY g",
    ];
    for query in queries {
        assert_eq!(
            rows(&mut on_conn, query),
            rows(&mut off_conn, query),
            "mixed-type key diverged with the store on: {query}"
        );
    }
}
