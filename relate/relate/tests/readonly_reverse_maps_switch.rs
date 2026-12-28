//! Fixed read-only declared-index reverse-map omission (ADR-1061) and its
//! diagnostic off-switch `RELATE_KEEP_READONLY_REVERSE_MAPS` (ADR-1010):
//! compares answers with reverse maps omitted vs kept across both WAL-tail
//! reopen and checkpoint reopen, for `OpenMode::ReadOnly` and
//! `OpenMode::Ephemeral`, while pinning that `Writable` and `Follow` always
//! keep their reverse maps.
//!
//! Own test binary: pins process-global `RELATE_KEEP_READONLY_REVERSE_MAPS`
//! via `EnvSeamWindow`.

mod common;

use relate::{Database, OpenMode, OpenOptions, Value};

fn seed_store(dir: &str, checkpoint: bool) {
    let db = Database::open(dir).unwrap();
    let mut c = db.connect().unwrap();
    c.query("CREATE RANGE INDEX idx_n_k FOR (n:N) ON (n.k)")
        .unwrap();
    c.query("CREATE RANGE INDEX idx_n_v FOR (n:N) ON (n.v)")
        .unwrap();
    c.query("CREATE TEXT INDEX idx_n_s FOR (n:N) ON (n.s)")
        .unwrap();
    c.query(
        "UNWIND range(1, 40) AS i \
         CREATE (:N { \
           k: i, \
           v: CASE i % 5 \
                WHEN 0 THEN i * 1.5 \
                WHEN 1 THEN 'tag-' + toString(i % 7) \
                WHEN 2 THEN date('2025-01-01') + duration({days: i}) \
                WHEN 3 THEN duration({days: i, seconds: i}) \
                ELSE [i, i + 1] \
              END, \
           s: 'alpha-' + toString(i) + '-omega' \
         })",
    )
    .unwrap();
    // Apply an update + delete so the WAL carries both post and forget ops.
    c.query("MATCH (n:N {k: 10}) SET n.s = 'updated-ten-omega'")
        .unwrap();
    c.query("MATCH (n:N {k: 20}) DELETE n").unwrap();
    if checkpoint {
        db.checkpoint().unwrap();
    }
    drop(c);
    drop(db);
}

const QUERIES: &[&str] = &[
    "MATCH (n:N) WHERE n.k = 7 RETURN n.k, n.s",
    "MATCH (n:N) WHERE n.k >= 5 AND n.k <= 12 RETURN n.k ORDER BY n.k",
    "MATCH (n:N) RETURN min(n.k), max(n.k), count(n)",
    "MATCH (n:N) WHERE n.v = 'tag-2' RETURN n.k ORDER BY n.k",
    "MATCH (n:N) WHERE n.v >= date('2025-01-10') AND n.v <= date('2025-01-25') RETURN n.k ORDER BY n.k",
    "MATCH (n:N) WHERE n.v = [4, 5] RETURN n.k ORDER BY n.k",
    "MATCH (n:N) WHERE n.s CONTAINS 'ten' RETURN n.k, n.s ORDER BY n.k",
    "MATCH (n:N) WHERE n.s STARTS WITH 'alpha-1' RETURN n.k ORDER BY n.k",
    "MATCH (n:N) WHERE n.s ENDS WITH 'omega' RETURN count(n)",
];

fn run_suite(db: &Database) -> Vec<Vec<Vec<Value>>> {
    let mut c = db.connect().unwrap();
    QUERIES.iter().map(|q| c.query(q).unwrap().rows).collect()
}

#[test]
fn fixed_readonly_reverse_map_omission_matches_general_path_across_wal_and_checkpoint() {
    for checkpoint in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();
        seed_store(path, checkpoint);

        for mode in [OpenMode::ReadOnly, OpenMode::Ephemeral] {
            let omitted = {
                let _on =
                    common::env_seam::EnvSeamWindow::clear("RELATE_KEEP_READONLY_REVERSE_MAPS");
                let db = Database::open_with(path, OpenOptions::with_mode(mode)).unwrap();
                assert_eq!(
                    db.declared_reverse_map_entries(),
                    0,
                    "fixed read-only open ({mode:?}, checkpoint={checkpoint}) must omit reverse maps"
                );
                run_suite(&db)
            };

            let kept = {
                let _off = common::env_seam::EnvSeamWindow::pin(&[(
                    "RELATE_KEEP_READONLY_REVERSE_MAPS",
                    "1",
                )]);
                let db = Database::open_with(path, OpenOptions::with_mode(mode)).unwrap();
                assert!(
                    db.declared_reverse_map_entries() > 0,
                    "RELATE_KEEP_READONLY_REVERSE_MAPS=1 must keep reverse maps ({mode:?})"
                );
                run_suite(&db)
            };

            assert_eq!(
                omitted, kept,
                "differential mismatch ({mode:?}, checkpoint={checkpoint})"
            );
        }

        // Writable and Follow opens always keep reverse maps even with the
        // switch unset.
        let _on = common::env_seam::EnvSeamWindow::clear("RELATE_KEEP_READONLY_REVERSE_MAPS");
        for mode in [OpenMode::Follow, OpenMode::Writable] {
            let db = Database::open_with(path, OpenOptions::with_mode(mode)).unwrap();
            assert!(
                db.declared_reverse_map_entries() > 0,
                "{mode:?} must always retain reverse maps (checkpoint={checkpoint})"
            );
        }
    }
}

#[test]
fn invalid_keep_readonly_reverse_maps_env_fails_open() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().to_str().unwrap();
    seed_store(path, true);

    let _bad =
        common::env_seam::EnvSeamWindow::pin(&[("RELATE_KEEP_READONLY_REVERSE_MAPS", "bogus")]);
    let err = Database::open_with(path, OpenOptions::with_mode(OpenMode::ReadOnly))
        .err()
        .expect("invalid RELATE_KEEP_READONLY_REVERSE_MAPS must fail open");
    let msg = err.to_string();
    assert!(
        msg.contains("RELATE_KEEP_READONLY_REVERSE_MAPS"),
        "expected variable name in error, got: {msg}"
    );
}
