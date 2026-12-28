//! ADR-1065's typed-column batch reads for the order and scan shapes: an
//! `ORDER BY` over a promoted key, a whole-node scan (`RETURN n`) and a
//! grouped count over a promoted key answer store-on exactly as store-off,
//! read each touched row group's typed column once per key (a contiguous run
//! never materializes a per-cell value), and issue no store point read. The
//! `PROFILE` operator tree stays the same store-on and store-off, and the
//! `WHERE`/`LIMIT` perturbations keep their answers. A child module of the
//! parity binary, which must stay its own test binary for the preview-Once
//! rule.

use std::collections::BTreeMap;

use relate::{Connection, Database, OpenOptions};

use super::plan_shape::plan_operators;
use super::whole_column_aggregates::seeded_statements;
use super::{exclusive, store_on};

/// 64 `:Item` nodes in 8-row groups — `key` on all but a ninth, `grp` and
/// `s` on all — plus 16 `:Other` nodes with a mixed-type `m`, so the scans
/// read promoted columns with nulls and a mixed-type key stays residual.
const SEED: [&str; 3] = [
    "UNWIND range(0, 63) AS i CREATE (:Item {key: i, grp: i % 4, s: 'v' + toString(i)})",
    "MATCH (n:Item) WHERE n.key % 9 = 0 REMOVE n.key",
    "UNWIND range(0, 15) AS i CREATE (:Other {m: CASE i % 3 WHEN 0 THEN i \
     WHEN 1 THEN toString(i) ELSE toFloat(i) END})",
];

/// A fresh store opened with `options` over [`SEED`], in 8-row row groups.
fn seeded(options: OpenOptions) -> (tempfile::TempDir, Database) {
    relate_executor::with_column_group_rows(8, || seeded_statements(&SEED, options))
}

/// One statement's rendered rows.
fn rows(conn: &mut Connection, statement: &str) -> Vec<Vec<String>> {
    conn.query(statement)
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

/// The order and scan shapes: the top-k `ORDER BY` spellings, the
/// whole-node scan, a plain property projection and the grouped count over
/// the key. `Some(columns)` marks an unfiltered shape whose typed-column
/// read the counters pin (the carried columns it reads); `None` marks a
/// perturbation whose answer and plan are the parity claim (a `WHERE`
/// scan's selectivity is unknown ahead of the chunk, so its survivors keep
/// the per-row read).
const SHAPES: [(&str, Option<i64>); 7] = [
    (
        "MATCH (n:Item) RETURN n.key ORDER BY n.key LIMIT 10",
        Some(1),
    ),
    (
        "MATCH (n:Item) RETURN n.key ORDER BY n.key DESC LIMIT 10",
        Some(1),
    ),
    (
        "MATCH (n:Item) RETURN n.key ORDER BY n.key SKIP 5 LIMIT 10",
        Some(1),
    ),
    ("MATCH (n) RETURN n LIMIT 10000", Some(3)),
    ("MATCH (n) RETURN n.key LIMIT 100", Some(1)),
    (
        "MATCH (n:Item) RETURN n.key AS k, count(n.key) AS c ORDER BY k",
        Some(1),
    ),
    ("MATCH (n:Item) WHERE n.key > 10 RETURN n LIMIT 100", None),
];

/// The number of row groups a shape's reads may touch: the 11 groups of the
/// 81-node seed.
const GROUPS: i64 = 11;

/// Every shape answers store-on exactly as store-off on a fresh pair of
/// opens, reads no store point cell, materializes no per-cell value, and its
/// cold read decodes at most one typed column per touched row group per key
/// it reads (the key alone for the order/projection/grouped shapes, every
/// carried column for the whole-node scan). `PROFILE` keeps the same
/// operator tree on both opens.
#[test]
fn order_and_scan_shapes_use_the_typed_columns_and_match_store_off() {
    let _exclusive = exclusive();
    for (statement, columns) in SHAPES {
        let (_on_dir, on_db) = seeded(store_on());
        let (_off_dir, off_db) = seeded(OpenOptions::default());
        assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
        let mut on = on_db.connect().unwrap();
        let mut off = off_db.connect().unwrap();

        let before = counters(&on_db);
        let _ = relate_executor::take_vortex_point_reads();
        let answer = rows(&mut on, statement);
        let point_reads = relate_executor::take_vortex_point_reads();
        let after = counters(&on_db);
        assert_eq!(
            answer,
            rows(&mut off, statement),
            "store-on diverged: {statement}"
        );
        assert_eq!(
            point_reads, 0,
            "a scan shape reads no store point cell: {statement}"
        );
        if let Some(columns) = columns {
            assert_eq!(
                after.decoded_cells - before.decoded_cells,
                0,
                "a contiguous scan run reads the typed group buffer, not \
                 cells: {statement}"
            );
            assert!(
                after.chunk_decodes - before.chunk_decodes <= (GROUPS * columns) as u64,
                "one decode per touched row group per column ({GROUPS} groups, \
                 {columns} columns), got {} on {statement}",
                after.chunk_decodes - before.chunk_decodes
            );
            assert!(
                after.chunk_decodes - before.chunk_decodes > 0,
                "the cold scan read decodes the typed columns: {statement}"
            );
        }

        let params = BTreeMap::new();
        assert_eq!(
            plan_operators(&mut on, statement, &params),
            plan_operators(&mut off, statement, &params),
            "the store tier moved the scan plan: {statement}"
        );
    }
}
