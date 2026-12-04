//! The RaBitQ binary companion (ADR-0424) is **on by default** for a
//! BINARY-quantized vector index: a SEARCH over the DDL-default index is
//! named `companion` in the PROFILE plan and in the `relate.plan/v1`
//! document, and every score it returns is the exact score. The diagnostic
//! switch `RELATE_VECTOR_COMPANION=off` sends it back to the exact paths,
//! and a non-BINARY index never engages it.
//!
//! This file is its own test binary: the shared `integration` binary pins a
//! `test-hooks` label allow-list before its first query, so it never
//! observes the production default. This binary touches no such seam and
//! drives the environment switch itself, so it is the one place the default
//! and the escape hatch are exercised end to end.

mod common;

use std::collections::BTreeMap;

use relate::{Connection, Database, Value};
use relate_executor::take_vector_companion_serves;
use relate_model::wire::plan_keys;

const DIM: usize = 4;
const DEFAULT_LABEL: &str = "CompanionDefaultDoc";
const OFF_LABEL: &str = "CompanionOffDoc";
const NONE_LABEL: &str = "CompanionNoneDoc";

/// The companion switch is process-wide; the shared env seam holds it (and
/// serializes the tests) for each test's span.
fn unset_companion() -> common::env_seam::EnvSeamWindow {
    common::env_seam::EnvSeamWindow::clear("RELATE_VECTOR_COMPANION")
}

fn companion_off() -> common::env_seam::EnvSeamWindow {
    common::env_seam::EnvSeamWindow::pin(&[("RELATE_VECTOR_COMPANION", "off")])
}

fn index(label: &str, quantization: Option<&str>) -> String {
    let quantization = quantization
        .map(|q| format!(", `vector.quantization.type`: '{q}'"))
        .unwrap_or_default();
    format!(
        "CREATE VECTOR INDEX idx_{label} FOR (n:{label}) ON (n.emb) WITH [n.grp] \
         OPTIONS {{indexConfig: {{`vector.dimensions`: {DIM}, \
         `vector.similarity_function`: 'cosine'{quantization}}}}}"
    )
}

fn populate(c: &mut Connection, label: &str) {
    c.query(&format!(
        "UNWIND range(0, 19) AS i CREATE (:{label} {{id: i, grp: i % 2, \
         emb: vector([toFloat(i % 5) / 4.0, 0.5, toFloat(i % 3) / 2.0, 0.25], \
         {DIM}, FLOAT32)}})"
    ))
    .unwrap();
}

/// The one search this file runs; `profile` selects the PROFILE prefix.
fn search(label: &str, profile: bool) -> String {
    format!(
        "{}MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
         FOR [1.0, 0.5, 0.0, 0.25] LIMIT 5) SCORE AS s RETURN n.id AS id, s",
        if profile { "PROFILE " } else { "" }
    )
}

fn rows(c: &mut Connection, statement: &str) -> Vec<(i64, u64)> {
    common::answer(c, statement, &BTreeMap::new())
}

/// The exact-path contract shared by the escape hatch and a non-BINARY
/// index: with `_switch` holding the process switch and an index quantized
/// as `quantization`, the packed matrix serves and the companion never runs.
fn assert_exact_paths(
    label: &str,
    quantization: Option<&str>,
    _switch: common::env_seam::EnvSeamWindow,
) {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(label, quantization)).unwrap();
    populate(&mut c, label);

    take_vector_companion_serves(label);
    let result = c.query(&search(label, true)).unwrap();
    assert_eq!(
        common::plan::vector_scans(&result),
        relate::VectorScanCounters {
            matrix: 1,
            ..Default::default()
        },
        "the exact packed matrix serves, never the companion"
    );
    assert_eq!(
        take_vector_companion_serves(label),
        0,
        "the companion never ran"
    );
}

#[test]
fn a_binary_index_is_companion_served_by_default_and_returns_exact_scores() {
    let _switch = unset_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(DEFAULT_LABEL, None)).unwrap();
    populate(&mut c, DEFAULT_LABEL);

    take_vector_companion_serves(DEFAULT_LABEL);
    let result = c.query(&search(DEFAULT_LABEL, true)).unwrap();
    assert_eq!(
        common::plan::vector_scans(&result),
        relate::VectorScanCounters {
            companion: 1,
            ..Default::default()
        },
        "the companion served"
    );
    assert_eq!(
        common::plan::plan_wire_vector_scan(&result),
        serde_json::json!({"matrix": 0, "value_scan": 0, "companion": 1}),
        "relate.plan/v1 names the companion path"
    );
    assert!(
        take_vector_companion_serves(DEFAULT_LABEL) > 0,
        "the companion side actually ran"
    );

    // Every returned score is the exact scan's score for that id: the same
    // statement inside a transaction with an unrelated uncommitted write
    // declines the companion and runs the exact sweep.
    let companion_rows = rows(&mut c, &search(DEFAULT_LABEL, false));
    let exact = common::declined_answer(&mut c, &search(DEFAULT_LABEL, false), &BTreeMap::new());
    assert_eq!(companion_rows.len(), 5);
    for (id, bits) in &companion_rows {
        let exact_bits = exact
            .iter()
            .find(|(exact_id, _)| exact_id == id)
            .map(|(_, bits)| *bits);
        assert_eq!(exact_bits, Some(*bits), "id {id} carries its exact score");
    }
}

#[test]
fn the_off_switch_restores_the_exact_paths() {
    assert_exact_paths(OFF_LABEL, None, companion_off());
}

#[test]
fn a_non_binary_index_never_engages_the_companion() {
    assert_exact_paths(NONE_LABEL, Some("NONE"), unset_companion());
}

#[test]
fn the_perturbations_of_one_search_land_on_the_same_companion_operator() {
    let _switch = unset_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(DEFAULT_LABEL, None)).unwrap();
    populate(&mut c, DEFAULT_LABEL);

    let (spellings, q) = common::vector::search_perturbations(DEFAULT_LABEL);
    let mut operator = None;
    for statement in &spellings {
        let result = c
            .query_with_params(statement, common::params(&[("q", q.clone())]))
            .unwrap();
        assert_eq!(
            common::plan::vector_scans(&result),
            relate::VectorScanCounters {
                companion: 1,
                ..Default::default()
            },
            "{statement}"
        );
        let node = common::plan::vector_scanning_node(&result);
        match &operator {
            None => operator = Some(node.operator.clone()),
            Some(first) => assert_eq!(first, &node.operator, "one operator, every spelling"),
        }
        assert_eq!(
            common::wire_arg(node, plan_keys::VECTOR_SCAN_COMPANION),
            Some(Value::Int(1)),
            "the wire names the companion path: {statement}"
        );
    }
}
