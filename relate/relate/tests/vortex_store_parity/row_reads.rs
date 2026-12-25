//! The row-by-row property reads (ADR-0734's row-read item): a plain
//! projection, ORDER BY / DISTINCT key materialization, the `OR` / `NOT` /
//! two-key `AND` predicate reads, a scan projection and whole-node
//! materialization answer store-on exactly as store-off, over duplicate,
//! unsorted and missing ids and a committed write past the store's snapshot and an uncommitted overlay.
//! A child module of the parity binary, which must stay its own test binary
//! for the preview-Once rule; the file split keeps the root under the
//! 1000-line gate.

use relate::Connection;
use relate::OpenOptions;

use super::super::exclusive;
use super::super::{rows, seeded_store, store_on};

/// The consumer queries, deterministic under `ORDER BY`/`LIMIT`: the read
/// shapes the measurement named — project, ORDER BY, DISTINCT, OR, NOT, a
/// two-key AND, a scan projection and whole-node materialization.
const QUERIES: [&str; 8] = [
    "MATCH (n:R) RETURN n.i AS i ORDER BY i",
    "MATCH (n:R) RETURN n.i AS i ORDER BY i DESC",
    "MATCH (n:R) RETURN DISTINCT n.i AS i ORDER BY i",
    "MATCH (n:R) WHERE n.i >= 30 OR n.i < 5 RETURN id(n) AS id ORDER BY id",
    "MATCH (n:R) WHERE NOT n.i = 10 RETURN id(n) AS id ORDER BY id",
    "MATCH (n:R) WHERE n.i >= 10 AND n.f < 30.0 RETURN id(n) AS id ORDER BY id",
    "MATCH (n:R) RETURN n.i AS i LIMIT 25",
    "MATCH (n:R) RETURN n AS n LIMIT 25",
];

/// An id list with a duplicate, unsorted ids and one the graph does not
/// hold, read one key at a time — the missing id answers null on both arms.
const ID_LIST: &str = "UNWIND [7, 0, 0, 9999, 3, 31, 31, 18] AS i WITH collect(i) AS ids \
     MATCH (n:R) WHERE id(n) IN ids RETURN id(n) AS id, n.i AS i ORDER BY id";

fn compare(off: &mut Connection, on: &mut Connection, statement: &str) {
    assert_eq!(
        rows(on, statement),
        rows(off, statement),
        "row read diverged: {statement}"
    );
}

/// Every consumer query, plus the id-list read, answers store-on exactly as
/// store-off through the restore, a committed delta write and an uncommitted
/// overlay that shadows the base for its own read.
#[test]
fn store_on_row_reads_match_store_off_through_writes() {
    let _exclusive = exclusive();
    // 40 nodes sealed into 8-row groups, so a scan crosses five groups and the
    // run promotion fires at every group boundary.
    const SEED: &str = "UNWIND range(0, 39) AS i CREATE (:R {i: i, f: toFloat(i)})";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    // The untouched base read.
    for query in QUERIES.iter().chain(std::iter::once(&ID_LIST)) {
        compare(&mut off, &mut on, query);
    }

    // A committed write advances past the store's snapshot: the changed row answers its new value from the compact record.
    for conn in [&mut off, &mut on] {
        conn.query("MATCH (n:R) WHERE id(n) = 5 SET n.i = -5, n.f = -5.5")
            .unwrap();
    }
    for query in QUERIES.iter().chain(std::iter::once(&ID_LIST)) {
        compare(&mut off, &mut on, query);
    }

    // An uncommitted transaction's overlay shadows the base for its own read.
    for conn in [&mut off, &mut on] {
        conn.begin().unwrap();
        conn.query("MATCH (n:R) WHERE id(n) = 17 SET n.i = -17, n.f = -17.5")
            .unwrap();
    }
    for query in QUERIES.iter().chain(std::iter::once(&ID_LIST)) {
        compare(&mut off, &mut on, query);
    }
    for conn in [&mut off, &mut on] {
        conn.rollback().unwrap();
    }
}

/// A cold point read and a cold whole-node read of one row decode the row
/// straight from the compressed row-group block (ADR-0734's synchronous cold
/// read), so every promoted cell kind and the edge rows answer store-on exactly
/// as store-off: Int, Float (a fraction), Utf8 and a null cell, an id the graph
/// does not hold, a committed delta's row and a node created after the
/// checkpoint (which lives only in the compact tier).
#[test]
fn store_on_cold_point_and_whole_node_reads_match_store_off() {
    let _exclusive = exclusive();
    // 40 nodes, every eighth row's `s` removed, so a point read of a null cell
    // and of an absent key are both exercised. Two statements, hence seeded
    // here rather than through the one-statement `seeded_store`.
    let seed = |options: OpenOptions| {
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap().to_string();
        {
            let db = relate::Database::open_with(&uri, options.clone()).unwrap();
            let mut conn = db.connect().unwrap();
            conn.query(
                "UNWIND range(0, 39) AS i \
                 CREATE (:R {i: i, f: toFloat(i) + 0.5, s: 'v' + toString(i)})",
            )
            .unwrap();
            conn.query("MATCH (n:R) WHERE n.i % 8 = 3 REMOVE n.s")
                .unwrap();
            db.checkpoint().unwrap();
        }
        (dir, relate::Database::open_with(&uri, options).unwrap())
    };
    let (_off_dir, off_db) = seed(OpenOptions::default());
    let (_on_dir, on_db) = relate_executor::with_column_group_rows(8, || seed(store_on()));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    // One row's every promoted cell (the point read of each key) and its whole
    // node. Id 3 is a null `s` cell; 0 and 39 bound the part; 9999 is absent.
    const IDS: [i64; 5] = [0, 1, 3, 5, 39];
    let point = |id: i64| {
        [
            format!("MATCH (n:R) WHERE id(n) = {id} RETURN n.i AS i"),
            format!("MATCH (n:R) WHERE id(n) = {id} RETURN n.f AS f"),
            format!("MATCH (n:R) WHERE id(n) = {id} RETURN n.s AS s"),
            format!("MATCH (n:R) WHERE id(n) = {id} RETURN properties(n) AS p"),
        ]
    };
    for id in IDS.iter().copied().chain(std::iter::once(9999)) {
        for statement in point(id) {
            compare(&mut off, &mut on, &statement);
        }
    }

    // A committed write advances past the snapshot: the changed row answers
    // its new values from the compact record.
    for conn in [&mut off, &mut on] {
        conn.query("MATCH (n:R) WHERE id(n) = 5 SET n.i = -5, n.f = -5.5, n.s = 'changed'")
            .unwrap();
    }
    for statement in point(5) {
        compare(&mut off, &mut on, &statement);
    }

    // A node created after the checkpoint lives only in the compact tier: its
    // point and whole-node reads still answer both arms identically.
    for conn in [&mut off, &mut on] {
        conn.query("CREATE (:R {i: 100, f: 100.5, s: 'new'})")
            .unwrap();
    }
    let id = rows(&mut on, "MATCH (n:R) WHERE n.i = 100 RETURN id(n) AS id");
    assert_eq!(
        id,
        rows(&mut off, "MATCH (n:R) WHERE n.i = 100 RETURN id(n) AS id"),
        "both arms assign the same post-checkpoint id"
    );
    let id = id[0][0].parse::<i64>().unwrap();
    for statement in point(id) {
        compare(&mut off, &mut on, &statement);
    }
}
