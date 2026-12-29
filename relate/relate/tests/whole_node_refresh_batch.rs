//! The whole-node refresh is the attached store's batch read (ADR-1065): a
//! store-off statement reads each row's node directly — no whole-node batch
//! read on the same compact records — while a store-on statement reads each
//! chunk's nodes through whole-node batch reads.
//!
//! A file of its own, not the shared integration binary: the counter it
//! reads is process-wide (the read may run on a lane worker), so a sibling
//! test's batch reads would land in its take/assert window — a reason no
//! text scan can see.
#![cfg(feature = "vortex-store")]

use relate::{Database, OpenOptions};

fn store_on() -> OpenOptions {
    OpenOptions {
        vortex_store: true,
        ..Default::default()
    }
}

/// One statement's rendered rows.
fn rows(conn: &mut relate::Connection, statement: &str) -> Vec<Vec<String>> {
    conn.query(statement)
        .unwrap_or_else(|error| panic!("query failed: {statement}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// A fresh store opened with `options`, seeded and checkpointed — the reopen
/// restores the checkpoint's parquet-wide part under the store tier.
fn seeded(seed: &str, options: OpenOptions) -> (tempfile::TempDir, Database) {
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

/// A store-off refresh reads each row's node directly: no whole-node batch
/// read for a paged `LIMIT`, a collected projection, a filtered scan or a
/// `properties(n)` item. The store-on refresh takes the batch read.
#[test]
fn the_store_off_refresh_reads_no_whole_node_batch() {
    const SEED: &str = "UNWIND range(0, 63) AS i CREATE (:Item {key: i, grp: i % 4})";
    let (_off_dir, off_db) = seeded(SEED, OpenOptions::default());
    let mut off = off_db.connect().unwrap();
    for statement in [
        "MATCH (n) RETURN n LIMIT 100",
        "MATCH (n) RETURN n",
        "MATCH (n:Item) WHERE n.key > 10 RETURN n",
        "MATCH (n) RETURN properties(n) LIMIT 100",
    ] {
        let _ = relate_executor::take_nodes_batch_reads();
        assert!(!rows(&mut off, statement).is_empty(), "{statement}");
        assert_eq!(
            relate_executor::take_nodes_batch_reads(),
            0,
            "the store-off refresh batch-read nodes: {statement}"
        );
    }

    let (_on_dir, on_db) = seeded(SEED, store_on());
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );
    let mut on = on_db.connect().unwrap();
    // The collected `RETURN n` projection takes the chunk prefetch; the
    // paged `LIMIT` path answers each row from the whole-node read it already
    // makes (no map), so it is asserted store-off above only.
    let statement = "MATCH (n:Item) RETURN n";
    let _ = relate_executor::take_nodes_batch_reads();
    assert!(!rows(&mut on, statement).is_empty(), "{statement}");
    assert!(
        relate_executor::take_nodes_batch_reads() > 0,
        "the store-on refresh never took the whole-node batch: {statement}"
    );
}
