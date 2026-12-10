//! `PATH [ ... ]` construction and `p1 || p2` path concatenation through
//! `relate::Database`, under every enabled-set combination of the
//! `path-construction` and `path-concatenation` gates (ADR-0371, ADR-0637).
//!
//! `path-concatenation` is a listed row — reopened per ADR-0756 (one row
//! edit, no gate rewrite), so its opt-in name resolves through every
//! preview source — while `path-construction` stays hidden: no preview
//! source can name it, so its legs opt in through the shared typed fixture.

mod common;

use relate::{query_result_to_wire, OpenOptions, PreviewFeatures, Value};
use relate_core::{preview_feature_disabled_text, PreviewFeature};
use serde_json::json;

use common::rows::{err_text, run};

const SEED: &str = "CREATE (a:A {n: 1})-[:R {w: 5}]->(b:B {n: 2})-[:S]->(c:C {n: 3}), (:D {n: 4})";
const CONSTRUCT: &str = "MATCH (a:A)-[r]->(b:B) RETURN PATH [a, r, b] AS p";
const CONCAT: &str = "MATCH p1 = (:A)-[]->(:B), p2 = (:B)-[]->(:C) RETURN p1 || p2 AS p";

/// A fresh seeded store opened with `features` enabled (`&[]` = none) —
/// [`common::fixtures::gated_connection`] plus this suite's seed data.
fn open_with(features: &[PreviewFeature]) -> relate::Connection {
    let mut conn = common::fixtures::gated_connection(features);
    run(&mut conn, SEED);
    conn
}

fn both() -> relate::Connection {
    open_with(&[
        PreviewFeature::PathConstruction,
        PreviewFeature::PathConcatenation,
    ])
}

fn closed_construction(conn: &mut relate::Connection) {
    let text = err_text(conn.query(CONSTRUCT));
    let expected = preview_feature_disabled_text(PreviewFeature::PathConstruction);
    assert!(text.contains(&expected), "{text}");
}

/// `||` on paths keeps the pre-existing operator error while its gate is
/// off (the gate admits path operands; nothing authored replaces the error).
fn closed_concatenation(conn: &mut relate::Connection) {
    let text = err_text(conn.query(CONCAT));
    assert!(
        text.contains("|| requires two strings or two lists"),
        "{text}"
    );
}

fn path_value(conn: &mut relate::Connection, query: &str) -> Value {
    run(conn, query).rows[0][0].clone()
}

/// The `(node count, relationship count)` of a path value.
fn path_shape(p: &Value) -> (usize, usize) {
    let Value::Path(path) = p else {
        panic!("expected a path value")
    };
    (path.nodes.len(), path.rels.len())
}

#[test]
fn unset_fails_closed_for_both_forms() {
    let mut c = open_with(&[]);
    closed_construction(&mut c);
    closed_concatenation(&mut c);
}

#[test]
fn each_flag_opens_only_its_own_form() {
    let mut c = open_with(&[PreviewFeature::PathConstruction]);
    path_value(&mut c, CONSTRUCT);
    closed_concatenation(&mut c);

    let mut c = open_with(&[PreviewFeature::PathConcatenation]);
    path_value(&mut c, CONCAT);
    closed_construction(&mut c);
}

#[test]
fn both_flags_open_both_forms() {
    let mut c = both();
    let built = path_value(&mut c, CONSTRUCT);
    assert_eq!(path_shape(&built).0, 2);
    let joined = path_value(&mut c, CONCAT);
    assert_eq!(path_shape(&joined), (3, 2));
}

#[test]
fn string_and_list_concatenation_are_never_gated() {
    let mut c = open_with(&[]);
    let r = run(&mut c, "RETURN 'a' || 'b' AS s, [1] || [2] AS l");
    assert_eq!(r.rows[0][0], Value::String("ab".into()));
}

#[test]
fn a_constructed_path_equals_the_matched_path() {
    let mut c = both();
    let built = path_value(&mut c, CONSTRUCT);
    let matched = path_value(&mut c, "MATCH p = (:A)-[]->(:B) RETURN p");
    assert_eq!(built, matched);
}

#[test]
fn relationship_direction_is_not_checked() {
    let mut c = both();
    // The relationship is stored A -> B; listing B first still forms a path.
    let reversed = path_value(&mut c, "MATCH (a:A)-[r]->(b:B) RETURN PATH [b, r, a] AS p");
    assert_eq!(path_shape(&reversed).1, 1);
}

#[test]
fn invalid_lists_and_boundaries_are_errors() {
    let mut c = both();
    for query in [
        // not alternating node, relationship, node
        "MATCH (a:A)-[r]->(b:B) RETURN PATH [a, b] AS p",
        "MATCH (a:A)-[r]->(b:B) RETURN PATH [r, a] AS p",
        "MATCH (a:A)-[r]->(b:B) RETURN PATH [a, r] AS p",
        // non-element values
        "RETURN PATH [1, 2, 3] AS p",
        // relationship not connecting its neighbours
        "MATCH (a:A)-[r]->(:B), (d:D) RETURN PATH [a, r, d] AS p",
        // boundary mismatch: p1 ends at B, p2 starts at C
        "MATCH p1 = (:A)-[]->(:B), p2 = (:B)-[]->(:C) RETURN p2 || p1 AS p",
        // non-path operand
        "MATCH p = (:A)-[]->(:B) RETURN p || 1 AS x",
    ] {
        let text = err_text(c.query(query));
        assert!(!text.is_empty(), "{query}");
        assert!(!text.contains("preview feature"), "{query}: {text}");
    }
}

#[test]
fn null_elements_and_operands_yield_null() {
    let mut c = both();
    for query in [
        "MATCH (a:A)-[r]->(b:B) RETURN PATH [a, null, b] AS p",
        "MATCH (a:A)-[r]->(b:B) RETURN PATH [null, r, b] AS p",
        "MATCH p = (:A)-[]->(:B) RETURN p || null AS p",
        "MATCH p = (:A)-[]->(:B) RETURN null || p AS p",
    ] {
        assert_eq!(path_value(&mut c, query), Value::Null, "{query}");
    }
}

#[test]
fn the_wire_encoding_of_a_built_path_matches_a_matched_one() {
    let mut c = both();
    let built = query_result_to_wire(&run(&mut c, CONSTRUCT)).unwrap();
    let matched =
        query_result_to_wire(&run(&mut c, "MATCH p = (:A)-[]->(:B) RETURN p AS p")).unwrap();
    assert_eq!(built["rows"], matched["rows"]);
    let cell = &built["rows"][0]["p"];
    let items = cell.as_array().expect("a path encodes as an element array");
    let kinds: Vec<_> = items.iter().map(|e| e["kind"].clone()).collect();
    assert_eq!(kinds, [json!("node"), json!("relationship"), json!("node")]);
    assert_eq!(items[1]["type"], json!("R"));
    assert_eq!(items[1]["properties"], json!({"w": 5}));
}

#[test]
fn a_concatenated_path_shares_the_boundary_node_once() {
    let mut c = both();
    let wire = query_result_to_wire(&run(&mut c, CONCAT)).unwrap();
    let kinds: Vec<_> = wire["rows"][0]["p"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        kinds,
        ["node", "relationship", "node", "relationship", "node"]
    );
}

#[test]
fn a_one_element_constructor_is_a_zero_length_path_when_path_is_unbound() {
    let mut conn = both();
    let p = path_value(&mut conn, "MATCH (a:A) RETURN PATH [a] AS p");
    assert_eq!(path_shape(&p), (1, 0));
}

#[test]
fn a_one_element_subscript_keeps_its_meaning_when_path_is_used_elsewhere() {
    let mut conn = both();
    // `path` is a bound list here: the subscript reading stands.
    assert_eq!(
        path_value(&mut conn, "WITH [10, 20] AS path RETURN path [1] AS x"),
        Value::Int(20)
    );
    // An interpolated-string embed cannot see the enclosing statement's
    // tokens, so it never reads the one-element constructor.
    assert_eq!(
        path_value(
            &mut conn,
            "WITH [10, 20] AS path RETURN s\"{path [1]}\" AS x"
        ),
        Value::String("20".into())
    );
    // `path` bound as a path variable elsewhere in the statement: subscript.
    let text = err_text(conn.query("MATCH path = (:A)-[]->(:B) RETURN PATH [1] AS x"));
    assert!(
        text.contains("UndefinedVariable: variable 'PATH' not defined"),
        "{text}"
    );
}

#[test]
fn a_one_element_constructor_over_a_non_node_is_a_typed_error() {
    let mut conn = both();
    let text = err_text(conn.query("RETURN PATH [1] AS p"));
    assert!(
        text.contains("InvalidArgumentType: PATH [ ... ] requires an alternating node"),
        "{text}"
    );
}

#[test]
fn a_one_element_form_without_the_flag_is_the_old_undefined_variable() {
    let mut conn = open_with(&[]);
    let text = err_text(conn.query("MATCH (a:A) RETURN PATH [a] AS p"));
    assert!(
        text.contains("UndefinedVariable: variable 'PATH' not defined"),
        "{text}"
    );
}

#[test]
fn the_path_concatenation_opt_in_name_enables_only_concatenation() {
    let mut conn = common::fixtures::connection_with(OpenOptions {
        preview: PreviewFeatures::parse("path-concatenation").unwrap(),
        ..Default::default()
    });
    run(&mut conn, SEED);

    let joined = path_value(&mut conn, CONCAT);
    assert_eq!(path_shape(&joined), (3, 2));

    // The still-hidden sibling scope stays closed and unnameable (ADR-0756).
    closed_construction(&mut conn);
    assert!(PreviewFeatures::parse("path-construction").is_err());

    // SHOW SETTINGS reports the resolved preview row.
    let settings = run(
        &mut conn,
        "SHOW SETTINGS 'relate.preview.path-concatenation' YIELD name, value RETURN name, value",
    );
    assert_eq!(settings.rows.len(), 1);
    assert_eq!(
        settings.rows[0][0],
        Value::String("relate.preview.path-concatenation".into())
    );
    assert_eq!(settings.rows[0][1], Value::String("true".into()));
}

#[test]
fn mismatched_path_boundaries_report_gqlstatus_22g0z_without_leaking_properties() {
    let mut conn = common::fixtures::gated_connection(&[PreviewFeature::PathConcatenation]);
    run(
        &mut conn,
        "CREATE (:City {name: 'Malmo'})-[:IS_IN]->(:Country {name: 'Sweden'}), \
         (:City {name: 'Atlantis'})",
    );

    for query in [
        "MATCH p1 = (:City {name: 'Malmo'})-[:IS_IN]->(:Country), \
         p2 = (:City {name: 'Atlantis'}) RETURN p1 || p2 AS p",
        "MATCH p1 = (:City {name: 'Malmo'}), p2 = (:City {name: 'Atlantis'}) RETURN p1 || p2 AS p",
    ] {
        let err = conn.query(query).expect_err(query);
        let info = relate_error::error_info(&err);
        assert_eq!(info.gql_status, "22G0Z", "{query}: {err}");
        assert_eq!(info.stage, relate_error::ErrorStage::Runtime, "{query}");
        let msg = err.to_string();
        for leaked in ["Malmo", "Atlantis", "Sweden"] {
            assert!(!msg.contains(leaked), "{query} leaked {leaked}: {msg}");
        }
    }
}

#[test]
fn single_node_chaining_list_extraction_and_plus_rejection() {
    let mut conn = common::fixtures::gated_connection(&[PreviewFeature::PathConcatenation]);
    run(
        &mut conn,
        "CREATE (a:A)-[:R]->(b:B)-[:S]->(c:C)-[:T]->(d:D)",
    );

    // Single-node path on left, right, and both sides.
    let left_single = path_value(
        &mut conn,
        "MATCH p1 = (a:A), p2 = (a)-[:R]->(:B)-[:S]->(:C) RETURN p1 || p2 AS p",
    );
    assert_eq!(path_shape(&left_single), (3, 2));

    let right_single = path_value(
        &mut conn,
        "MATCH p1 = (:A)-[:R]->(:B)-[:S]->(c:C), p2 = (c) RETURN p1 || p2 AS p",
    );
    assert_eq!(path_shape(&right_single), (3, 2));

    let both_single = path_value(&mut conn, "MATCH p1 = (b:B), p2 = (b) RETURN p1 || p2 AS p");
    assert_eq!(path_shape(&both_single), (1, 0));

    // Chained concatenation across three paths.
    let chained = path_value(
        &mut conn,
        "MATCH p1 = (:A)-[:R]->(b:B), p2 = (b)-[:S]->(c:C), p3 = (c)-[:T]->(:D) \
         RETURN p1 || p2 || p3 AS p",
    );
    assert_eq!(path_shape(&chained), (4, 3));

    // Path extracted from a list.
    let from_list = path_value(
        &mut conn,
        "MATCH p0 = (a:A)-[:R]->(b:B) WITH [a, b, p0] AS x \
         MATCH p1 = (b2:B)-[:S]->(:C) WHERE b2 = x[1] RETURN x[2] || p1 AS p",
    );
    assert_eq!(path_shape(&from_list), (3, 2));

    // Addition of two paths is still a type error.
    let err = conn
        .query("MATCH p1 = (:A)-[:R]->(b:B), p2 = (b)-[:S]->(:C) RETURN p1 + p2 AS p")
        .expect_err("path + path must fail");
    assert_eq!(relate_error::error_info(&err).gql_status, "22G03");
}
