//! ADR-0703's `RELATE_PREVIEW=vortex-store` gate: the process-wide preview
//! row opts an open into the store with no typed field set, and a reopen of a
//! parquet-wide checkpoint then loads its promoted node columns.
//!
//! A file of its own, not the shared integration binary: `RELATE_PREVIEW` is
//! read once per open and set for the whole process here, so a sibling test
//! in the same binary would observe it (the process-state rule in
//! `docs/testing/test-binaries.md`).

#![cfg(feature = "vortex-store")]

use relate::Database;

/// Eight `:P` nodes, two keys on every one of them, checkpointed wide.
fn seeded(uri: &str) {
    let db = Database::open(uri).unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("UNWIND range(0, 7) AS i CREATE (:P {i: i, s: 'n' + toString(i)})")
        .unwrap();
    db.checkpoint().unwrap();
}

#[test]
fn the_preview_row_opts_a_parquet_wide_reopen_in() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    seeded(&uri);

    std::env::set_var("RELATE_PREVIEW", "vortex-store");
    let db = Database::open(&uri).unwrap();
    assert!(
        db.vortex_store_attached(),
        "the preview row alone opts the open in"
    );
    assert_eq!(db.vortex_parts(), 1, "the checkpoint's node part loaded");
    let mut conn = db.connect().unwrap();
    let rows = conn
        .query("MATCH (n:P) RETURN count(n) AS c, sum(n.i) AS s")
        .unwrap();
    assert_eq!(rows.rows[0][0].as_int(), Some(8));
    assert_eq!(rows.rows[0][1].as_int(), Some(28));
    std::env::remove_var("RELATE_PREVIEW");
}
