//! `LOAD CSV` suite helpers: the opted-in store options, the one-source
//! statement runner, and the denied-source assertions.

use std::path::Path;

use relate::{Database, Error, OpenOptions, Value};

/// A writable store whose `LOAD CSV` local root is `root`, with an
/// optional per-file byte cap.
pub fn options(root: &Path, limit: Option<u64>) -> OpenOptions {
    OpenOptions {
        load_csv_dir: Some(root.to_path_buf()),
        load_csv_max_bytes: limit,
        mode: relate::OpenMode::Writable,
        ..OpenOptions::default()
    }
}

/// Writes `bytes` as `name` in a fresh `LOAD CSV` root and opens a store
/// over it (through the one seam-held open path); the returned directory
/// keeps the root alive for the store's lifetime.
pub fn store_with(name: &str, bytes: &[u8]) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(name), bytes).unwrap();
    let db = super::env_seam::open(":memory:", options(dir.path(), None));
    (dir, db)
}

/// `LOAD CSV FROM $src AS row RETURN row` over `source`.
pub fn csv(db: &Database, source: &str) -> Result<Vec<Vec<Value>>, Error> {
    let mut conn = db.connect().unwrap();
    conn.query_with_params(
        "LOAD CSV FROM $src AS row RETURN row",
        super::values::params(&[("src", Value::String(source.into()))]),
    )
    .map(|r| r.rows)
}

/// Loading `source` fails with exactly `message`, and the error never
/// echoes the source.
pub fn assert_denied(db: &Database, source: &str, message: &str) {
    let error = csv(db, source).unwrap_err();
    assert_eq!(error, Error::execution(message));
    assert!(!error.to_string().contains(source));
}

pub fn assert_remote_not_enabled(db: &Database, source: &str) {
    assert_denied(db, source, "LOAD CSV remote sources are not enabled");
}

pub fn assert_unavailable(db: &Database, source: &str) {
    assert_denied(db, source, "LOAD CSV file unavailable");
}
