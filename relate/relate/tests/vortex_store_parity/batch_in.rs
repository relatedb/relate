//! The store-on `id(n)` batch read (ADR-0734): the shape the A/B harness's
//! `batch_in_*` and `batch_range` probes measure — `MATCH (n) WHERE id(n) IN
//! [...]` / `id(n) >= .. AND id(n) < ..` feeding a zero-hop aggregate
//! (`count(n.key)`). The aggregate reads each touched row group once through the
//! store's typed gather — one decode per group, never a point cell per id — and
//! answers store-on exactly as store-off over duplicate, unsorted, gapped,
//! other-label, missing and overlay-shadowed ids.
//!
//! A child of the parity binary: the store-off oracle is a second open in the
//! same process, which must stay its own binary for the preview-Once rule. The
//! parent file is at its 1000-line gate, so this hangs off `batch_projection`.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Connection, Database, OpenOptions, Value};
use relate_core::with_query_threads;

use super::super::exclusive;
use super::{rows, seeded_store, store_on};

/// 40 000 `:Item` nodes sealed into 1000-row groups (an id's group is
/// `id / 1000`), and three `:Other` nodes per `UNWIND` row (120 000 in all,
/// interleaved with the items) — ids 40 000 and 40 002 among them, in group 40.
const SEED: &str = "UNWIND range(0, 39999) AS i CREATE (:Item {key: i, grp: i % 10}) \
     CREATE (:Other {key: 0}), (:Other {key: 0}), (:Other {key: 0})";

/// 4000 `:Item` nodes (`grp = i % 10`, id = `key`), the OR-shape fixture.
const OR_SEED: &str = "UNWIND range(0, 3999) AS i CREATE (:Item {key: i, grp: i % 10})";

/// ids 100..199 with `grp = i % 10`: 20 rows, ten of each arm.
const OR_SHAPE: &str =
    "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = 1 OR n.grp = 2) \
     RETURN count(n.key) AS v";

/// Drain the process-wide store counters so the next statement's reads are the
/// only delta a measurement sees.
fn drain() {
    relate_executor::take_vortex_point_reads();
    relate_executor::take_vortex_cursor_hits();
}

/// One store-on statement's rendered answer, the point cells it read, and its
/// `chunk_decodes` delta — the counter probe the fix is judged by.
fn counted(conn: &mut Connection, db: &Database, statement: &str) -> (Vec<Vec<String>>, u64, i64) {
    drain();
    let before = db
        .vortex_store_counters()
        .expect("the store-on side carries counters")
        .chunk_decodes;
    let answer = rows(conn, statement);
    let point_reads = relate_executor::take_vortex_point_reads();
    let after = db.vortex_store_counters().unwrap().chunk_decodes;
    (answer, point_reads, i64::try_from(after - before).unwrap())
}

/// A batch `IN` of mixed ids — unsorted, a duplicate, a gap, a missing id and
/// two `:Other` ids (groups 0, 2 and 40) — over a zero-hop `count(n.key)`
/// decodes exactly one column of each touched group, reads no store point cell,
/// and answers the six existing ids exactly as store-off.
#[test]
fn store_on_batch_in_reads_one_decode_per_group() {
    let _exclusive = exclusive();
    const IN: &str = "[500, 3, 2999, 2001, 3, 40000, 999999, 40002]";
    // The six existing ids fall in groups 0 (3, 500), 2 (2001, 2999), 40
    // (40000, 40002) — three groups.
    const GROUPS: i64 = 3;
    let statement = format!("MATCH (n) WHERE id(n) IN {IN} RETURN count(n.key) AS v");

    let (_off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on) =
        relate_executor::with_column_group_rows(1000, || seeded_store(store_on(), SEED));
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the part"
    );
    let mut off = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    // Pinned single-threaded so the serial batch lane runs and the decode count
    // is deterministic rather than split across MVCC workers.
    let (answer, point_reads, decodes) =
        with_query_threads(1, || counted(&mut on_conn, &on, &statement));
    assert_eq!(
        answer,
        vec![vec!["6".to_string()]],
        "the six existing ids answer"
    );
    assert_eq!(
        rows(&mut off, &statement),
        answer,
        "store-on matches store-off"
    );
    assert_eq!(point_reads, 0, "no store point cell is read");
    assert_eq!(
        decodes, GROUPS,
        "exactly one group decode per touched group"
    );
}

/// The same batch `IN` over ids a committed update and a committed delete
/// shadowed: the store's typed column declines under the delta and the batched
/// row read merges each version instead — each group holding an unchanged row is
/// decoded once, a group whose ids the delta answers whole is not decoded at all,
/// and no store point cell is read for any of them.
#[test]
fn store_on_batch_in_shadowed_ids_read_one_decode_per_group() {
    let _exclusive = exclusive();
    // A single label, one row per id: 4000 `:Item` nodes of 1000-row groups (an
    // id's group is `id / 1000`), so the delta's rows and the unchanged rows'
    // groups are known exactly.
    const SHADOW_SEED: &str = "UNWIND range(0, 3999) AS i CREATE (:Item {key: i, grp: i % 10})";
    const IN: &str = "[3, 7, 1500, 2500]";
    // ids 3 and 7 (the shadowed pair) sit in group 0, 1500 in group 1 and 2500 in
    // group 2: the two unchanged groups decode once each.
    const COLD_GROUPS: i64 = 2;
    let statement = format!("MATCH (n) WHERE id(n) IN {IN} RETURN count(n.key) AS v");

    let (_off_dir, off) = seeded_store(OpenOptions::default(), SHADOW_SEED);
    let (_on_dir, on) =
        relate_executor::with_column_group_rows(1000, || seeded_store(store_on(), SHADOW_SEED));
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the part"
    );
    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    // A committed update past the snapshot and a committed delete: both land in
    // the store's delta overlay, so the batch column declines and the batched
    // row read answers.
    for conn in [&mut off_conn, &mut on_conn] {
        conn.query("MATCH (n:Item) WHERE id(n) = 3 SET n.grp = 99")
            .unwrap();
        conn.query("MATCH (n:Item) WHERE id(n) = 7 DETACH DELETE n")
            .unwrap();
    }

    let (answer, point_reads, decodes) =
        with_query_threads(1, || counted(&mut on_conn, &on, &statement));
    // ids 3, 1500 and 2500 answer a non-null key; id 7 is the tombstone.
    assert_eq!(
        answer,
        vec![vec!["3".to_string()]],
        "the updated id counts, the deleted one does not"
    );
    assert_eq!(
        rows(&mut off_conn, &statement),
        answer,
        "store-on matches store-off"
    );
    assert_eq!(point_reads, 0, "no store point cell is read");
    assert_eq!(
        decodes, COLD_GROUPS,
        "one decode per group holding an unchanged row, never one per id"
    );
}

/// A contiguous id range (`id(n) >= .. AND id(n) < ..`) over the same aggregate
/// decodes each of the two groups its 2000 rows span once and reads no point
/// cell.
#[test]
fn store_on_batch_range_reads_one_decode_per_group() {
    let _exclusive = exclusive();
    // ids 1000..2999 fall in groups 1 and 2 — two groups, 2000 rows.
    const RANGE: &str = "MATCH (n) WHERE id(n) >= 1000 AND id(n) < 3000 RETURN count(n.key) AS v";
    const GROUPS: i64 = 2;

    let (_off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on) =
        relate_executor::with_column_group_rows(1000, || seeded_store(store_on(), SEED));
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the part"
    );
    let mut off = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();

    let (answer, point_reads, decodes) =
        with_query_threads(1, || counted(&mut on_conn, &on, RANGE));
    assert_eq!(answer, vec![vec!["2000".to_string()]]);
    assert_eq!(rows(&mut off, RANGE), answer, "store-on matches store-off");
    assert_eq!(point_reads, 0, "no store point cell is read");
    assert_eq!(
        decodes, GROUPS,
        "exactly one group decode per touched group"
    );
}

/// An `id(n)` range conjunct the OR-union serve does not answer itself is still
/// applied to the union's ids: `(n.grp = 1 OR n.grp = 2)` serves a union the
/// range never bounds, so a stream that skipped it would answer the whole
/// population's arms. Every `OR`/`AND`/`NOT`/range/`IN`/`$param`/mirror
/// perturbation of that shape answers the exact count on both sides.
#[test]
fn store_on_or_served_ids_keep_the_id_range() {
    let _exclusive = exclusive();
    let (_off_dir, off) = seeded_store(OpenOptions::default(), OR_SEED);
    let (_on_dir, on_db) =
        relate_executor::with_column_group_rows(100, || seeded_store(store_on(), OR_SEED));
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the part"
    );
    let mut off = off.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    let none = BTreeMap::new();
    let arms = BTreeMap::from([
        ("a".to_string(), Value::Int(1)),
        ("b".to_string(), Value::Int(2)),
    ]);
    // The exact count each shape over the same 100-id range answers.
    let cases: [(&str, &BTreeMap<String, Value>, i64); 10] = [
        // The bug shape, and the same disjunction mirrored.
        (OR_SHAPE, &none, 20),
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = 2 OR n.grp = 1) \
             RETURN count(n.key) AS v",
            &none,
            20,
        ),
        // A three-arm union; an `AND` on top of the union; a union arm no index
        // serves (the union declines and the id range serves alone).
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 \
             AND (n.grp = 1 OR n.grp = 2 OR n.grp = 3) RETURN count(n.key) AS v",
            &none,
            30,
        ),
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = 1 OR n.grp = 2) \
             AND n.grp < 2 RETURN count(n.key) AS v",
            &none,
            10,
        ),
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = 1 OR n.missing = 2) \
             RETURN count(n.key) AS v",
            &none,
            10,
        ),
        // `NOT` over the union, and the union as an `IN` list.
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND NOT (n.grp = 1 OR n.grp = 2) \
             RETURN count(n.key) AS v",
            &none,
            80,
        ),
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND n.grp IN [1, 2] \
             RETURN count(n.key) AS v",
            &none,
            20,
        ),
        // The `$param` arms; the mirrored range operators; the unlabelled
        // pattern.
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = $a OR n.grp = $b) \
             RETURN count(n.key) AS v",
            &arms,
            20,
        ),
        (
            "MATCH (n:Item) WHERE id(n) > 99 AND id(n) <= 199 AND (n.grp = 1 OR n.grp = 2) \
             RETURN count(n.key) AS v",
            &none,
            20,
        ),
        (
            "MATCH (n) WHERE id(n) >= 100 AND id(n) < 200 AND (n.grp = 1 OR n.grp = 2) \
             RETURN count(n.key) AS v",
            &none,
            20,
        ),
    ];

    for (statement, params, expected) in cases {
        let expected = vec![vec![expected.to_string()]];
        assert_eq!(
            answer_with(&mut off, statement, (*params).clone()),
            expected,
            "store-off diverged from the id-range count: {statement}"
        );
        assert_eq!(
            answer_with(&mut on, statement, (*params).clone()),
            expected,
            "store-on diverged from the id-range count: {statement}"
        );
    }

    // The union-served answer costs no store point cell: the 20 bounded ids read
    // as one batch, never one property read per id.
    let (answer, point_reads, _decodes) =
        with_query_threads(1, || counted(&mut on, &on_db, OR_SHAPE));
    assert_eq!(answer, vec![vec!["20".to_string()]]);
    assert_eq!(point_reads, 0, "no store point cell is read");
}

/// One statement's cells through the `with_params` path so a `$param` batch is
/// exercised, rendered the same [`rows`] way.
fn answer_with(
    conn: &mut Connection,
    statement: &str,
    params: BTreeMap<String, Value>,
) -> Vec<Vec<String>> {
    conn.query_with_params(statement, params)
        .unwrap_or_else(|error| panic!("query failed: {statement}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// The batch shapes the harness and the store tier cross — an `IN` literal and
/// `$param`, a range, a list mixing present, missing and another label's ids, an
/// empty list, a plain count and a projection — answer store-on exactly as
/// store-off through a committed update and delete and an uncommitted overlay.
#[test]
fn store_on_batch_in_matches_store_off_across_shapes() {
    let _exclusive = exclusive();
    const SEED: &str =
        "UNWIND range(0, 3999) AS i CREATE (:Item {key: i, grp: i % 10}) CREATE (:Other {key: -1})";
    let (_off_dir, off) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on) =
        relate_executor::with_column_group_rows(100, || seeded_store(store_on(), SEED));
    assert!(
        on.vortex_parts() >= 1,
        "the store-on side restores the part"
    );
    let mut off = off.connect().unwrap();
    let mut on = on.connect().unwrap();

    let none = BTreeMap::new();
    let ids = BTreeMap::from([(
        "ids".to_string(),
        Value::List(Arc::new(vec![
            Value::Int(3999),
            Value::Int(0),
            Value::Int(7),
            Value::Int(7),
            Value::Int(99999),
        ])),
    )]);
    let cases: [(&str, &BTreeMap<String, Value>); 8] = [
        // A literal IN list with a duplicate and a missing id.
        (
            "MATCH (n) WHERE id(n) IN [3, 500, 2001, 3, 999999] RETURN count(n.key) AS v",
            &none,
        ),
        // The same list as a `$param`.
        ("MATCH (n) WHERE id(n) IN $ids RETURN count(n.key) AS v", &ids),
        // A contiguous range.
        (
            "MATCH (n) WHERE id(n) >= 100 AND id(n) < 200 RETURN count(n.key) AS v",
            &none,
        ),
        // Present, missing and another label's id (4000 is the `:Other` node),
        // with the label applied so the other-label id drops.
        (
            "MATCH (n:Item) WHERE id(n) IN [0, 4000, 3999, 123456] RETURN count(n.key) AS v",
            &none,
        ),
        // An empty list.
        ("MATCH (n:Item) WHERE id(n) IN [] RETURN count(n.key) AS v", &none),
        // `count(*)` and `count(n)` over a duplicate-bearing list.
        (
            "MATCH (n:Item) WHERE id(n) IN [0, 40, 80, 40] RETURN count(*) AS c, count(n) AS cn",
            &none,
        ),
        // A projection of the ids (duplicates collapse to one node each).
        (
            "MATCH (n:Item) WHERE id(n) IN [3999, 0, 500, 500] RETURN id(n) AS id, n.key AS k ORDER BY id",
            &none,
        ),
        // A range over the label.
        (
            "MATCH (n:Item) WHERE id(n) >= 100 AND id(n) < 200 RETURN n.key AS k ORDER BY k",
            &none,
        ),
    ];

    let compare = |off: &mut Connection, on: &mut Connection, phase: &str| {
        for (statement, params) in cases {
            let expected = answer_with(off, statement, (*params).clone());
            let actual = answer_with(on, statement, (*params).clone());
            assert_eq!(
                actual, expected,
                "{phase}: store-on diverged on `{statement}`"
            );
        }
    };

    // The base checkpoint.
    compare(&mut off, &mut on, "base");

    // A committed update and delete past the snapshot: the changed id answers
    // its new value, the deleted id drops from every batch it appears in.
    for conn in [&mut off, &mut on] {
        conn.query("MATCH (n:Item) WHERE id(n) = 3 SET n.key = -3, n.grp = 99")
            .unwrap();
        conn.query("MATCH (n:Item) WHERE id(n) = 7 DETACH DELETE n")
            .unwrap();
    }
    compare(&mut off, &mut on, "committed");

    // A transaction's own uncommitted write shadows the base for its read.
    for conn in [&mut off, &mut on] {
        conn.begin().unwrap();
        conn.query("MATCH (n:Item) WHERE id(n) = 100 SET n.key = -100")
            .unwrap();
    }
    compare(&mut off, &mut on, "overlay");
    for conn in [&mut off, &mut on] {
        conn.rollback().unwrap();
    }
}
