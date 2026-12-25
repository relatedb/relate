//! ADR-0734 point 2's loader, end to end: a parquet-wide checkpoint reopened
//! with the `vortex-store` opt-in builds the row-group store straight from
//! the shards' decoded Arrow batches, and the store's batched row read over
//! every id and every promoted key answers exactly the compact records'
//! values — nulls (a key absent on a row), a deleted id's gap, an id the
//! graph never held, ints, floats, bools and strings included. The same
//! checkpoint reopened store-off is the oracle.

#![cfg(feature = "vortex-store")]

use std::sync::Arc;

use relate::{Database, OpenOptions, Value};
use relate_storage::{MemoryVfs, Vfs};

/// The promoted keys every seeded row carries on at least half the rows.
const KEYS: [&str; 4] = ["age", "score", "ok", "name"];

fn store_on() -> OpenOptions {
    OpenOptions {
        vortex_store: true,
        ..Default::default()
    }
}

/// Ten `:N` rows carrying all four promoted types beside a residual list, a
/// nullable `age`, and a deleted id gap at the low end.
fn seed_and_checkpoint(db: &Database) {
    let mut conn = db.connect().unwrap();
    conn.query(
        "CREATE (:N {age: 10, score: 1.5, ok: true, name: 'a', tags: [1, 2]}), \
               (:N {age: 20, score: 2.5, ok: false, name: 'b', tags: [3]}), \
               (:N {age: 30, score: 3.5, ok: true, name: 'c', tags: [4]}), \
               (:N {score: 4.5, ok: false, name: 'd', tags: [5]}), \
               (:N {age: 50, score: 5.5, ok: true, name: 'e', tags: []}), \
               (:N {age: 60, score: 6.5, ok: false, name: 'f', tags: [6, 7]}), \
               (:N {age: 70, score: 7.5, ok: true, name: 'g', tags: [8]}), \
               (:N {age: 80, score: 8.5, ok: false, name: 'h', tags: [9]}), \
               (:N {age: 90, score: 9.5, ok: true, name: 'i', tags: [10]}), \
               (:N {age: 100, score: 10.5, ok: false, name: 'j', tags: [11]})",
    )
    .unwrap();
    // The id gap: nothing at these nodes' ids survives.
    conn.query("MATCH (n:N) WHERE n.age = 10 OR n.age = 30 DETACH DELETE n")
        .unwrap();
    db.checkpoint().unwrap();
}

/// Each live node's id and its four promoted cells, `None` for an absent key,
/// read from the ordinary query path.
fn query_cells(db: &Database) -> Vec<(i64, Vec<Option<Value>>)> {
    let mut conn = db.connect().unwrap();
    let result = conn
        .query(
            "MATCH (n) RETURN id(n) AS id, n.age AS age, n.score AS score, \
             n.ok AS ok, n.name AS name ORDER BY id(n)",
        )
        .unwrap();
    result
        .rows
        .into_iter()
        .map(|row| {
            let id = row[0].as_int().expect("an int id");
            let cells = row[1..]
                .iter()
                .map(|value| (value != &Value::Null).then(|| value.clone()))
                .collect();
            (id, cells)
        })
        .collect()
}

/// One store-on reopen's store read against the store-off oracle: the part
/// loaded, every live id is served with the oracle's cells, and the ids the
/// graph does not hold are misses.
fn assert_loader_parity(open: impl Fn(OpenOptions) -> Database) {
    {
        let db = open(OpenOptions::default());
        seed_and_checkpoint(&db);
    }
    let off = open(OpenOptions::default());
    let expected = query_cells(&off);
    assert_eq!(expected.len(), 8, "ten rows less the two deleted");
    drop(off);

    let db = open(store_on());
    assert!(db.vortex_store_attached(), "the loader attached the store");
    assert_eq!(db.vortex_parts(), 1, "one parquet-wide node part");
    assert_eq!(
        query_cells(&db),
        expected,
        "the query path answers as store-off"
    );

    let ids: Vec<i64> = expected.iter().map(|(id, _)| *id).collect();
    let rows = db
        .vortex_read_rows(&ids, &KEYS)
        .expect("the store serves the open's timestamp")
        .expect("a store is attached");
    assert_eq!(rows.len(), ids.len());
    for (row, (id, cells)) in rows.iter().zip(&expected) {
        assert!(row.0, "id {id} is served");
        assert_eq!(&row.1, cells, "id {id}'s cells equal the compact values");
    }
    // A deleted id's gap and an id the graph never held are misses: the
    // compact record answers them.
    let missing = db
        .vortex_read_rows(&[0, 1000], &KEYS)
        .expect("the store serves the open's timestamp")
        .expect("a store is attached");
    assert!(
        missing.iter().all(|row| !row.0),
        "ids outside the parts are misses"
    );
}

#[test]
fn the_loader_reads_parquet_wide_shards_as_the_compact_records_do() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    assert_loader_parity(|opts| Database::open_with(&uri, opts).unwrap());
}

#[test]
fn the_loader_reads_a_memory_vfs_checkpoint_as_the_compact_records_do() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    assert_loader_parity(|opts| Database::open_vfs(Arc::clone(&vfs), opts).unwrap());
}
