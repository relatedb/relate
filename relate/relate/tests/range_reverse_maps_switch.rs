//! The RANGE index's per-node reverse maps are not built on a fixed
//! read-only open, and the diagnostic switch `RELATE_RANGE_REVERSE_MAPS=on`
//! forces them back on. A read-only open must answer exactly what the
//! forced-on open answers over generated schemas (labels, key names,
//! counts across the one-id/many-id posting boundary, and every value
//! family the index keys), after a checkpoint and after a WAL replay.
//!
//! This file is its own test binary: the switch is read once at every
//! `Database::open` and the variable is process-global, so a sibling test in
//! the shared `integration` binary could observe a pinned window.

#![forbid(unsafe_code)]

mod common;

use common::env_seam::{self, EnvSeamWindow};
use relate::{CreateMode, Database, OpenMode, OpenOptions, Value};

const SWITCH: &str = "RELATE_RANGE_REVERSE_MAPS";

/// The switch window: `Some(value)` pins it, `None` leaves it unset.
fn window(switch: Option<&str>) -> EnvSeamWindow {
    match switch {
        Some(value) => EnvSeamWindow::pin(&[(SWITCH, value)]),
        None => EnvSeamWindow::clear(SWITCH),
    }
}

fn read_only() -> OpenOptions {
    OpenOptions {
        mode: OpenMode::ReadOnly,
        create: CreateMode::MustExist,
        ..Default::default()
    }
}

/// One value per `i`, cycling through every family the index keys: unique
/// ints and floats (one-id postings), shared strings (many-id postings),
/// bounded and out-of-window temporals, a zoned datetime, durations, a NaN,
/// lists and booleans. `modulus` shifts which `i` lands in which family.
fn value_expr(modulus: usize) -> String {
    format!(
        "CASE i % {modulus} \
         WHEN 0 THEN i \
         WHEN 1 THEN toFloat(i) + 0.5 \
         WHEN 2 THEN 'str' + toString(i % 7) \
         WHEN 3 THEN date('2024-01-01') + duration({{days: i % 5}}) \
         WHEN 4 THEN localdatetime('2024-01-01T00:00:00') + duration({{minutes: i}}) \
         WHEN 5 THEN datetime('2024-01-01T00:00:00[Europe/Berlin]') + duration({{hours: i % 3}}) \
         WHEN 6 THEN duration({{days: i % 4}}) \
         WHEN 7 THEN 0.0 / 0.0 \
         WHEN 8 THEN [i % 3, 1] \
         WHEN 9 THEN i % 2 = 0 \
         WHEN 10 THEN localdatetime('9999-01-01T00:00:00') \
         ELSE i % 13 END"
    )
}

/// The probes: every read the range index serves, over the `{L}` label.
/// Each returns ids only, so a NaN-bearing value never enters a row
/// comparison.
const PROBES: &[&str] = &[
    "MATCH (n:{L}) WHERE n.{K} = 5 RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = 1.5 RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = 'str3' RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = true RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = [1, 1] RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = duration({days: 2}) RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = date('2024-01-02') RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} = datetime('2024-01-01T01:00:00[Europe/Berlin]') \
     RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} > 10 RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} <= 'str4' RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} >= date('2024-01-03') RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} < duration({days: 3}) RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} STARTS WITH 'str' RETURN n.i AS i ORDER BY i",
    "MATCH (n:{L}) WHERE n.{K} IS NOT NULL RETURN count(n) AS c",
    "MATCH (n:{L}) WHERE n.{K} > 0 RETURN min(n.{K}) AS lo, max(n.{K}) AS hi",
    "MATCH (n:{L}) WHERE n.{K} IS NOT NULL RETURN n.i AS i ORDER BY n.{K}, i LIMIT 9",
    "MATCH (n:{L}) WHERE n.{K} IS NOT NULL RETURN n.i AS i ORDER BY n.{K} DESC, i LIMIT 9",
];

fn probe(template: &str, label: &str, key: &str) -> String {
    template.replace("{L}", label).replace("{K}", key)
}

/// One generated schema: a label pair (indexed and plain twin), the key name,
/// the node count and the value-family modulus.
struct Schema {
    label: &'static str,
    key: &'static str,
    count: usize,
    modulus: usize,
}

const SCHEMAS: &[Schema] = &[
    // One id per key almost everywhere, a handful of shared strings.
    Schema {
        label: "Solo",
        key: "k",
        count: 7,
        modulus: 11,
    },
    // Crosses the one-id/many-id boundary on every shared family.
    Schema {
        label: "Crowd",
        key: "weight_of_it",
        count: 300,
        modulus: 11,
    },
    // Few families, many ids per key.
    Schema {
        label: "Narrow",
        key: "v2",
        count: 64,
        modulus: 3,
    },
    // Every family, a larger population.
    Schema {
        label: "Wide",
        key: "payload",
        count: 1200,
        modulus: 12,
    },
];

fn build(uri: &str, schema: &Schema) {
    let db = env_seam::open(uri, OpenOptions::default());
    let mut conn = db.connect().unwrap();
    let Schema {
        label,
        key,
        count,
        modulus,
    } = schema;
    let value = value_expr(*modulus);
    for l in [label.to_string(), format!("{label}Plain")] {
        common::rows::run(
            &mut conn,
            &format!("UNWIND range(1, {count}) AS i CREATE (:{l} {{i: i, {key}: {value}}})"),
        );
    }
    common::rows::run(
        &mut conn,
        &format!("CREATE RANGE INDEX idx_{label} FOR (n:{label}) ON (n.{key})"),
    );
}

/// A write after the first checkpoint, left in the WAL: the reopen replays
/// it and indexes it with the rest.
fn write_tail(uri: &str, schema: &Schema) {
    let db = env_seam::open(uri, OpenOptions::default());
    let mut conn = db.connect().unwrap();
    let Schema { label, key, .. } = schema;
    for l in [label.to_string(), format!("{label}Plain")] {
        common::rows::run(
            &mut conn,
            &format!(
                "UNWIND range(5000, 5040) AS i CREATE (:{l} {{i: i, {key}: 'str' + toString(i % 7)}})"
            ),
        );
        common::rows::run(
            &mut conn,
            &format!("MATCH (n:{l}) WHERE n.i = 2 SET n.{key} = 'str3'"),
        );
    }
}

fn answers(db: &Database, schema: &Schema, label: &str) -> Vec<Vec<Vec<Value>>> {
    let mut conn = db.connect().unwrap();
    PROBES
        .iter()
        .map(|template| common::rows::run(&mut conn, &probe(template, label, schema.key)).rows)
        .collect()
}

/// Opens `uri` read-only under the switch (`None` is unset) and answers the
/// probes against the indexed label.
fn read_only_answers(uri: &str, schema: &Schema, switch: Option<&str>) -> Vec<Vec<Vec<Value>>> {
    let _window = window(switch);
    let db = env_seam::open(uri, read_only());
    answers(&db, schema, schema.label)
}

/// The two store shapes a read-only open loads: everything in a checkpoint,
/// then a write-ahead-log tail beyond it.
#[derive(Debug, Clone, Copy)]
enum Stage {
    Checkpoint,
    WalReplay,
}

#[test]
fn read_only_answers_equal_the_forced_on_and_the_unindexed_twin_across_schemas() {
    for schema in SCHEMAS {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("db");
        let uri = relate_test_support::uri(&store);
        let _unset = EnvSeamWindow::clear(SWITCH);
        build(uri, schema);
        for stage in [Stage::Checkpoint, Stage::WalReplay] {
            match stage {
                Stage::Checkpoint => env_seam::open(uri, OpenOptions::default())
                    .checkpoint()
                    .unwrap(),
                Stage::WalReplay => write_tail(uri, schema),
            }
            let auto = read_only_answers(uri, schema, None);
            let on = read_only_answers(uri, schema, Some("on"));
            let twin = {
                let db = env_seam::open(uri, read_only());
                answers(&db, schema, &format!("{}Plain", schema.label))
            };
            let what = format!("{} after {stage:?}", schema.label);
            assert_eq!(auto, on, "{what}: auto and on disagree");
            assert_eq!(
                auto, twin,
                "{what}: the index and its unindexed twin disagree"
            );
            let served = auto.iter().filter(|rows| !rows.is_empty()).count();
            assert!(
                served >= PROBES.len() / 2,
                "{what}: only {served} of {} probes answered a row; the \
                 differential would be vacuous",
                PROBES.len()
            );
        }
    }
}

#[test]
fn the_switch_accepts_auto_and_on_and_an_unknown_value_fails_the_open() {
    for accepted in ["auto", " ON ", "", "  "] {
        let _window = EnvSeamWindow::pin(&[(SWITCH, accepted)]);
        env_seam::open(":memory:", OpenOptions::default());
    }
    let _window = EnvSeamWindow::pin(&[(SWITCH, "off")]);
    let err = match env_seam::try_open(":memory:", OpenOptions::default()) {
        Ok(_) => panic!("an unknown switch value must fail the open"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("invalid RELATE_RANGE_REVERSE_MAPS"), "{err}");
    assert!(err.contains("expected auto or on"), "{err}");
}

/// The census view of the reverse maps per open mode (research only: the
/// census is a measurement API).
#[cfg(feature = "research")]
mod census {
    use super::*;

    fn reverse_entries(uri: &str, options: OpenOptions, switch: Option<&str>) -> (u64, u64) {
        let _window = window(switch);
        let db = env_seam::open(uri, options);
        let declared = db.sol_graph().heap_census().declared;
        (declared.range_reverse_entries, declared.range_posted_ids)
    }

    #[test]
    fn only_a_fixed_read_only_open_leaves_the_reverse_maps_unbuilt() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("db");
        let uri = relate_test_support::uri(&store);
        let _unset = EnvSeamWindow::clear(SWITCH);
        let schema = &SCHEMAS[1];
        build(uri, schema);
        env_seam::open(uri, OpenOptions::default())
            .checkpoint()
            .unwrap();
        let ephemeral = OpenOptions {
            mode: OpenMode::Ephemeral,
            ..Default::default()
        };

        let (frozen, posted) = reverse_entries(uri, read_only(), None);
        assert_eq!(frozen, 0, "a read-only open builds no reverse map");
        assert!(posted > 0, "the index itself is built: {posted} postings");
        assert_eq!(reverse_entries(uri, ephemeral.clone(), None).0, 0);

        let (forced, forced_posted) = reverse_entries(uri, read_only(), Some("on"));
        assert!(forced > 0, "the switch forces the maps on a read-only open");
        assert_eq!(forced_posted, posted, "the forward postings are the same");

        let (writable, _) = reverse_entries(uri, OpenOptions::default(), None);
        assert!(writable > 0, "a writable open keeps the maps: {writable}");
        let follower = OpenOptions {
            mode: OpenMode::Follow,
            create: CreateMode::MustExist,
            ..Default::default()
        };
        assert!(
            reverse_entries(uri, follower, None).0 > 0,
            "a follower drains"
        );
    }
}

/// Measurement, not a gate: the steady-state RSS an open of a persisted
/// store with one range-indexed integer per node adds, read-only (reverse
/// maps unbuilt) against the forced-on open. Each leg runs in its own
/// process, against a store built once by the first, so neither inherits the
/// other's freed pages:
///
/// ```text
/// RELATE_RSS_STORE=/tmp/rss-store cargo test -p relate --test range_reverse_maps_switch \
///     rss_build -- --ignored --exact --nocapture
/// RELATE_RSS_STORE=/tmp/rss-store cargo test -p relate --test range_reverse_maps_switch \
///     rss_read_only -- --ignored --exact --nocapture
/// RELATE_RSS_STORE=/tmp/rss-store RELATE_RANGE_REVERSE_MAPS=on cargo test -p relate \
///     --test range_reverse_maps_switch rss_read_only -- --ignored --exact --nocapture
/// ```
const RSS_NODES: i64 = 1_000_000;

fn rss_store() -> String {
    std::env::var("RELATE_RSS_STORE").expect("set RELATE_RSS_STORE to a scratch directory")
}

#[test]
#[ignore = "measurement"]
fn rss_build() {
    let uri = rss_store();
    let db = Database::open(&uri).unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("CREATE RANGE INDEX rss_idx FOR (n:Rss) ON (n.v)")
        .unwrap();
    conn.query(&format!(
        "UNWIND range(1, {RSS_NODES}) AS i CREATE (:Rss {{v: i}})"
    ))
    .unwrap();
    db.checkpoint().unwrap();
}

#[test]
#[ignore = "measurement"]
fn rss_read_only() {
    let uri = rss_store();
    let before =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    let db = Database::open_with(&uri, read_only()).unwrap();
    let mut conn = db.connect().unwrap();
    let rows = conn
        .query("MATCH (n:Rss) WHERE n.v = 777 RETURN n.v AS v")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    let after =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    println!(
        "switch={:?}: RSS delta {} MiB, {} bytes per node",
        std::env::var(SWITCH).ok(),
        (after - before) >> 20,
        (after - before) / RSS_NODES as u64
    );
}
