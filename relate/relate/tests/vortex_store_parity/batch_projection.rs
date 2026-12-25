//! The N-id batch read (ADR-0734): the seek-then-project projection of an
//! id batch answers store-on exactly as store-off over duplicate, unsorted,
//! absent, cross-group and changed ids. A child module of the parity binary,
//! which must stay its own test binary for the preview-Once rule; the file
//! split keeps the root under the 1000-line gate.

use relate::Connection;
use relate::OpenOptions;

use super::exclusive;
use super::{rows, seeded_store, store_on};

// The parent parity file sits at its 1000-line gate and this module rides the
// same test binary, so it hangs off this child module's file instead.
#[path = "batch_in.rs"]
mod batch_in;
#[path = "bool_filters.rs"]
mod bool_filters;
#[path = "float_agg.rs"]
mod float_agg;
#[path = "in_list_count.rs"]
mod in_list_count;
#[path = "row_reads.rs"]
mod row_reads;

/// `properties(n)` and `n.k` after a `Seek::Ids` agree on both arms over
/// duplicate ids, unsorted ids, an id the graph does not hold, ids spanning
/// several row groups, and ids a committed write past the snapshot or an
/// uncommitted transaction (the overlay) changed: the changed rows answer
/// their new values, never a stale base cell.
#[test]
fn store_on_batch_projection_matches_store_off() {
    let _exclusive = exclusive();
    // 40 nodes sealed into 8-row groups, so the id batch spans five groups.
    const SEED: &str =
        "UNWIND range(0, 39) AS i CREATE (:P {i: i, s: 'n' + toString(i), f: toFloat(i)})";
    // Duplicate, unsorted, spanning ids plus one the graph does not hold.
    const IDS: &str = "[39, 0, 0, 17, 5, 9999, 8, 33, 33, 3]";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    let batch = |proj: &str| {
        format!(
            "UNWIND {IDS} AS i WITH collect(i) AS ids MATCH (n:P) WHERE id(n) IN ids \
             RETURN id(n) AS id, {proj} AS v ORDER BY id"
        )
    };
    let compare = |off: &mut Connection, on: &mut Connection, statement: &str| {
        assert_eq!(
            rows(on, statement),
            rows(off, statement),
            "batch projection diverged: {statement}"
        );
    };
    let probes = || ["properties(n)", "n.i"];

    // The untouched base read, both probes.
    for proj in probes() {
        compare(&mut off, &mut on, &batch(proj));
    }

    // A committed write advances past the store's snapshot: the changed row answers its new value from the compact record.
    for conn in [&mut off, &mut on] {
        conn.query("MATCH (n:P) WHERE id(n) = 5 SET n.i = -5")
            .unwrap();
    }
    for proj in probes() {
        compare(&mut off, &mut on, &batch(proj));
    }

    // An uncommitted transaction's overlay shadows the base for its own read.
    for conn in [&mut off, &mut on] {
        conn.begin().unwrap();
        conn.query("MATCH (n:P) WHERE id(n) = 17 SET n.i = -17")
            .unwrap();
    }
    for proj in probes() {
        compare(&mut off, &mut on, &batch(proj));
    }
    for conn in [&mut off, &mut on] {
        conn.rollback().unwrap();
    }
}

/// A plain `var.key` projection over a scan resolves one typed column per
/// candidate chunk through the store's slice path: the statement reads no
/// store point cell. An `ORDER BY` page whose projection and keys are plain
/// `var.key` reads resolves them for the same chunk — the bounded sink's
/// candidate batch — so it too reads no per-row point cell. An expression
/// operand (not a plain property) still reads the store per row, the
/// counter's own liveness check.
#[test]
fn batch_projection_reads_no_point_cells() {
    let _exclusive = exclusive();
    const SEED: &str = "UNWIND range(0, 99) AS i CREATE (n:Q {i: i})-[:R]->(n)";
    let (_dir, db) = relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(db.vortex_parts() >= 1, "the store-on side has a source");
    let mut conn = db.connect().unwrap();
    let drain = || {
        relate_executor::take_vortex_point_reads();
        relate_executor::take_vortex_cursor_hits();
    };
    // The open's own reads are not this test's subject.
    drain();

    for statement in [
        "MATCH (n:Q) RETURN n.i AS v",
        "MATCH (n:Q) WITH n RETURN n.i AS v",
        "MATCH (n:Q) RETURN DISTINCT n.i ORDER BY n.i",
        "MATCH (n:Q) RETURN n.i ORDER BY n.i LIMIT 5",
    ] {
        let _ = rows(&mut conn, statement);
        assert_eq!(
            relate_executor::take_vortex_point_reads(),
            0,
            "the batch path answers every row: {statement}"
        );
    }

    drain();
    let _ = rows(&mut conn, "MATCH (n:Q) RETURN n.i + 1 AS v");
    assert!(
        relate_executor::take_vortex_point_reads() > 0,
        "an expression operand still reads the store per row"
    );
}

/// The physical path's batched projection (ADR-0914's `Project`): a single-node
/// scan projection gathers one typed column per projected key for the chunk, so
/// it answers store-on exactly as store-off over Int, Float, Utf8 and Bool
/// cells, a null cell (rows 40..59 carry no `f`/`b`), a key no row carries and
/// a multi-property projection — and reads no store point cell answering them.
#[test]
fn store_on_physical_projection_matches_store_off_across_value_kinds() {
    let _exclusive = exclusive();
    const SEED: &str = "UNWIND range(0, 39) AS i CREATE (:V {i: i, f: toFloat(i) / 4, s: 'v' + toString(i), b: i % 2 = 0}) \
         UNWIND range(40, 59) AS j CREATE (:V {i: j, s: 'v' + toString(j)})";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    // Each statement is one `MATCH (n) RETURN …` — the physical `Project`
    // over the scan, with no clause the physical path declines.
    const PROJECTIONS: [&str; 6] = [
        "n.i AS v",
        "n.f AS v",
        "n.s AS v",
        "n.b AS v",
        "n.missing AS v",
        "n.i AS i, n.f AS f, n.s AS s, n.b AS b",
    ];
    for projection in PROJECTIONS {
        let statement = format!("MATCH (n:V) RETURN {projection}");
        assert_eq!(
            rows(&mut on, &statement),
            rows(&mut off, &statement),
            "the physical projection diverged store-on vs store-off: {statement}"
        );
    }

    // The multi-property projection is the batch gather's: the chunk's four
    // carried key columns answer every row, so no store point cell is read.
    relate_executor::take_vortex_point_reads();
    relate_executor::take_vortex_cursor_hits();
    let _ = rows(
        &mut on,
        "MATCH (n:V) RETURN n.i AS i, n.f AS f, n.s AS s, n.b AS b",
    );
    assert_eq!(
        relate_executor::take_vortex_point_reads(),
        0,
        "the physical projection reads no store point cell"
    );
}

/// An `ORDER BY` key the projection does not output is one store slice for the
/// candidate chunk, never a point read per row — the sort key's batch read.
/// The same holds for a `DISTINCT` key.
#[test]
fn order_and_distinct_keys_read_no_point_cells() {
    let _exclusive = exclusive();
    const SEED: &str = "UNWIND range(0, 199) AS i CREATE (:K {i: i, j: 199 - i})";
    let (_dir, db) = relate_executor::with_column_group_rows(16, || seeded_store(store_on(), SEED));
    assert!(db.vortex_parts() >= 1, "the store-on side has a source");
    let mut conn = db.connect().unwrap();
    let drain = || {
        relate_executor::take_vortex_point_reads();
        relate_executor::take_vortex_cursor_hits();
    };
    drain();

    // `ORDER BY n.j` reads a property the projection does not produce: the
    // chunk's slice answers it, so no per-row point read remains.
    let _ = rows(
        &mut conn,
        "MATCH (n:K) RETURN n.i AS v ORDER BY n.j LIMIT 5",
    );
    let reads = relate_executor::take_vortex_point_reads();
    let hits = relate_executor::take_vortex_cursor_hits();
    assert_eq!(
        reads, 0,
        "the ORDER BY key is one slice per chunk (cursor hits {hits})"
    );

    // A DISTINCT over the promoted key is the batch path too.
    drain();
    let _ = rows(&mut conn, "MATCH (n:K) RETURN DISTINCT n.i AS v ORDER BY v");
    assert_eq!(
        relate_executor::take_vortex_point_reads(),
        0,
        "the DISTINCT key is batched"
    );
}
