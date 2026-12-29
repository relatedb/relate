//! The grouped label-scan shapes (ADR-1065): a label scan with a property
//! predicate grouping by a property — the bare key, its literal `substring`
//! slice, a Float, a Bool, an `Int` range and a multi-aggregate group —
//! answers store-on exactly as store-off over generated data whose schema
//! varies (null cells, a mixed-type residual key, two labels, row groups
//! smaller than the batch), and the carried grouping key reads the store's
//! encoded column: one key-column batch read per surviving batch, no store
//! point read, no per-cell decode. The `PROFILE` operator tree stays the
//! same store-on and store-off across the predicate perturbations. A child
//! module of the parity binary, which must stay its own binary for the
//! preview-Once rule.

use std::collections::BTreeMap;

use relate::OpenOptions;

use super::plan_shape::plan_operators;
use super::{counters, exclusive, rows, rows_with, seeded_in_groups, store_on};

/// 96 `:User` nodes in 8-row groups — a `tag` string with nulls, an `age`
/// Int with nulls, a `reg` string with nulls, a Float, a Bool and a
/// mixed-type `m` that stays residual — beside 24 `:Admin` nodes carrying
/// the same key shapes, so a label scan and a null group both answer.
const SEED: [&str; 3] = [
    "UNWIND range(0, 95) AS i CREATE (:User {age: 18 + (i % 7), \
     tag: CASE WHEN i % 5 = 0 THEN null ELSE 'g' + toString(i % 3) END, \
     reg: CASE WHEN i % 7 = 0 THEN null ELSE '200' + toString(i % 4) + '-04-03 00:00:00.0' END, \
     f: toFloat(i) / 10.0, b: i % 2 = 0, \
     m: CASE WHEN i % 3 = 0 THEN i ELSE 'x' + toString(i) END})",
    "MATCH (n:User) WHERE n.age % 11 = 0 REMOVE n.age",
    "UNWIND range(0, 23) AS j CREATE (:Admin {age: j, \
     tag: 'g' + toString(j % 2), reg: '199' + toString(j % 10) + '-01-01 00:00:00.0', \
     f: toFloat(j), b: j % 3 = 0})",
];

/// What one grouped shape pins beyond the answer.
enum Pinned {
    /// The morsel lane's key-column path: the number of keys the scan reads
    /// (the grouping key alone), so the decode budget bounds its reads.
    Column(u64),
    /// An operand-carrying grouped fold: the answer is the parity claim and
    /// the key column still took the path.
    Fold,
    /// The physical grouped count (no `ORDER BY` is its shape): the store
    /// tier changes how its chunks answer, never the answer, and the morsel
    /// lane never runs.
    Physical,
}

/// The grouped label-scan shapes: a bare property key (Utf8, Int, Float,
/// Bool), a null group, the literal `substring` key, a filtered range, the
/// operand-carrying grouped folds and the physical grouped count.
const SHAPES: [(&str, Pinned); 11] = [
    (
        "MATCH (u:User) WHERE u.tag IS NOT NULL RETURN u.tag AS g, count(*) AS c ORDER BY g",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User WHERE u.tag IS NOT NULL) RETURN u.tag AS g, count(*) AS c ORDER BY g",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) RETURN u.tag AS g, count(*) AS c ORDER BY g",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) WHERE u.reg IS NOT NULL \
         RETURN substring(u.reg, 0, 4) AS y, count(*) AS c ORDER BY y",
        Pinned::Column(1),
    ),
    (
        "MATCH (a:Admin) RETURN substring(a.reg, 0, 3) AS y, count(*) AS c ORDER BY y",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) WHERE u.age >= 20 AND u.age <= 22 \
         RETURN u.age AS a, count(*) AS c ORDER BY a",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) RETURN u.f AS f, count(*) AS c ORDER BY f",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) RETURN u.b AS b, count(*) AS c ORDER BY b",
        Pinned::Column(1),
    ),
    (
        "MATCH (u:User) RETURN u.tag AS g, count(u.age) AS c ORDER BY g",
        Pinned::Fold,
    ),
    (
        "MATCH (u:User) RETURN u.tag AS g, count(*) AS c, min(u.age) AS lo, \
         max(u.age) AS hi ORDER BY g",
        Pinned::Fold,
    ),
    (
        "MATCH (u:User) RETURN u.tag AS g, count(*) AS c",
        Pinned::Physical,
    ),
];

/// The 8-row groups the 96-node `:User` seed spans in each part.
const USER_GROUPS: u64 = 12;

/// Every grouped label-scan shape answers store-on exactly as store-off on
/// a fresh pair of opens, and the store-on side groups by the carried key
/// column's encoded cells: one typed decode per touched row group, no
/// per-row key batch read, no store point read, no ascending-cursor cell,
/// and no per-cell value.
#[test]
fn grouped_label_scans_read_the_store_columns_and_match_store_off() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    assert!(on_db.vortex_parts() >= 1, "the store-on side has a source");
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();

    for (statement, pinned) in SHAPES {
        let _ = relate_executor::take_grouped_key_column_reads();
        let _ = relate_executor::take_column_fold_answers();
        let _ = relate_executor::take_vortex_point_reads();
        let _ = relate_executor::take_vortex_cursor_hits();
        let before = counters(&on_db);
        let answer = rows(&mut on, statement);
        let after = counters(&on_db);
        let key_reads = relate_executor::take_grouped_key_column_reads();
        let column_answers = relate_executor::take_column_fold_answers();
        let point_reads = relate_executor::take_vortex_point_reads();
        let cursor_hits = relate_executor::take_vortex_cursor_hits();
        assert_eq!(
            answer,
            rows(&mut off, statement),
            "store-on diverged: {statement}"
        );
        assert_eq!(
            point_reads, 0,
            "a grouped label scan issues no store point read: {statement}"
        );
        assert_eq!(
            cursor_hits, 0,
            "a grouped label scan reads no ascending-cursor cell: {statement}"
        );
        match pinned {
            pinned @ (Pinned::Column(_) | Pinned::Fold) => {
                assert!(
                    column_answers > 0,
                    "the grouped key took the store's carried-column fold: {statement}"
                );
                assert_eq!(
                    key_reads, 0,
                    "the carried-column fold replaces the per-row key read: {statement}"
                );
                assert_eq!(
                    after.decoded_cells - before.decoded_cells,
                    0,
                    "a typed key column reads the group buffer, not cells: {statement}"
                );
                let bound = match pinned {
                    Pinned::Column(keys) => keys,
                    Pinned::Fold => 3,
                    Pinned::Physical => unreachable!(),
                };
                assert!(
                    after.chunk_decodes - before.chunk_decodes <= USER_GROUPS * bound,
                    "one typed decode per touched row group per key ({USER_GROUPS} groups, \
                     {bound} keys), got {} on {statement}",
                    after.chunk_decodes - before.chunk_decodes
                );
            }
            Pinned::Physical => {
                assert_eq!(
                    column_answers, 0,
                    "the physical grouped count answers through its own operator: {statement}"
                );
                assert_eq!(
                    key_reads, 0,
                    "the physical grouped count answers through its own operator: {statement}"
                );
            }
        }
    }

    // The store-off arm opens no store, so it never takes the column path.
    let _ = relate_executor::take_grouped_key_column_reads();
    let _ = relate_executor::take_column_fold_answers();
    let _ = rows(&mut off, SHAPES[0].0);
    assert_eq!(
        relate_executor::take_grouped_key_column_reads(),
        0,
        "the store-off arm answered a grouped scan through the store's columns"
    );
    assert_eq!(
        relate_executor::take_column_fold_answers(),
        0,
        "the store-off arm answered a grouped scan through the carried-column fold"
    );
}

/// A grouping key the store does not carry (a mixed-type column stays
/// residual) declines the column path and answers through the compact
/// records exactly as store-off — the parity claim holds for a schema the
/// store cannot promote.
#[test]
fn a_residual_grouping_key_declines_the_column_path_but_matches() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    const STATEMENT: &str = "MATCH (u:User) RETURN u.m AS m, count(*) AS c ORDER BY m";

    let _ = relate_executor::take_grouped_key_column_reads();
    let _ = relate_executor::take_column_fold_answers();
    let answer = rows(&mut on, STATEMENT);
    assert_eq!(
        answer,
        rows(&mut off, STATEMENT),
        "the residual key's grouped answer diverged store-on"
    );
    assert_eq!(
        relate_executor::take_grouped_key_column_reads(),
        0,
        "a residual key is never read from a store column"
    );
    assert_eq!(
        relate_executor::take_column_fold_answers(),
        0,
        "a residual key never reaches the carried-column fold"
    );
}

/// A `substring` key over a non-string cell (the builtin's own type rule)
/// answers store-on exactly as store-off — the same rows, or the same
/// error: the column path never substitutes a value for the builtin's
/// answer.
#[test]
fn a_substring_key_over_a_non_string_column_answers_like_store_off() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    const STATEMENT: &str = "MATCH (u:User) RETURN substring(u.age, 0, 2) AS a, count(*) AS c";
    let answer = |conn: &mut relate::Connection| -> Result<Vec<Vec<String>>, String> {
        conn.query(STATEMENT)
            .map(|result| {
                result
                    .rows
                    .into_iter()
                    .map(|row| row.iter().map(ToString::to_string).collect())
                    .collect()
            })
            .map_err(|error| error.to_string())
    };

    assert_eq!(
        answer(&mut on),
        answer(&mut off),
        "the non-string substring key diverged store-on"
    );
}

/// The grouped label scan keeps its operator tree across the predicate
/// spellings — an `IS NOT NULL` filter in the clause `WHERE` and in the
/// pattern, its `NOT ... IS NULL` mirror, a `$param` range versus a literal,
/// and the mirrored comparison operands — and every spelling answers
/// store-on exactly as store-off.
#[test]
fn the_grouped_scan_plan_survives_the_predicate_perturbations() {
    let _exclusive = exclusive();
    let (_on_dir, on_db) = seeded_in_groups(&SEED, store_on());
    let (_off_dir, off_db) = seeded_in_groups(&SEED, OpenOptions::default());
    let mut on = on_db.connect().unwrap();
    let mut off = off_db.connect().unwrap();
    let literal = BTreeMap::new();
    let param = BTreeMap::from([
        ("lo".to_string(), relate::Value::Int(20)),
        ("hi".to_string(), relate::Value::Int(22)),
        (
            "tag".to_string(),
            relate::Value::String("g1".to_string().into()),
        ),
    ]);

    const BASE: &str =
        "MATCH (u:User) WHERE u.tag IS NOT NULL RETURN u.tag AS g, count(*) AS c ORDER BY g";
    let cases: [(&str, &BTreeMap<String, relate::Value>); 8] = [
        (BASE, &literal),
        (
            "MATCH (u:User WHERE u.tag IS NOT NULL) RETURN u.tag AS g, count(*) AS c ORDER BY g",
            &literal,
        ),
        (
            "MATCH (u:User) WHERE NOT u.tag IS NULL RETURN u.tag AS g, count(*) AS c ORDER BY g",
            &literal,
        ),
        (
            "MATCH (u:User) WHERE u.tag IS NOT NULL AND u.age >= 20 \
             RETURN u.tag AS g, count(*) AS c ORDER BY g",
            &literal,
        ),
        (
            "MATCH (u:User) WHERE u.age >= 20 AND u.age <= 22 \
             RETURN u.age AS a, count(*) AS c ORDER BY a",
            &literal,
        ),
        (
            "MATCH (u:User) WHERE u.age >= $lo AND u.age <= $hi \
             RETURN u.age AS a, count(*) AS c ORDER BY a",
            &param,
        ),
        (
            "MATCH (u:User) WHERE $lo <= u.age AND $hi >= u.age \
             RETURN u.age AS a, count(*) AS c ORDER BY a",
            &param,
        ),
        (
            "MATCH (u:User) WHERE u.tag IS NOT NULL AND u.tag = $tag \
             RETURN u.tag AS g, count(*) AS c ORDER BY g",
            &param,
        ),
    ];

    for (statement, params) in cases {
        let off_ops = plan_operators(&mut off, statement, params);
        let on_ops = plan_operators(&mut on, statement, params);
        assert_eq!(
            on_ops, off_ops,
            "the store tier moved the grouped plan: {statement}"
        );
        assert!(
            on_ops.iter().any(|operator| operator == "EagerAggregation"),
            "the perturbation moved the grouped scan off its aggregate: {statement}: {on_ops:?}"
        );
        assert_eq!(
            rows_with(&mut on, statement, params),
            rows_with(&mut off, statement, params),
            "the grouped answers diverged: {statement}"
        );
    }
}
