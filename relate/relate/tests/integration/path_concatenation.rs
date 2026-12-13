//! The `p1 || p2` path concatenation as default dialect: the value
//! semantics (the boundary join, null propagation, single-node and
//! chained shapes, the malformed-path rejection), the reference's
//! static operand typing (compile-time `Type mismatch: expected to be …`
//! sentences, the parameter form naming the parameter), the runtime
//! expected/actual mismatch the dynamic shapes answer, and the
//! concatenated path as a value — a filter, a subquery export, a
//! chain. The `path-construction` gate matrix is `path_values_gates.rs`'s;
//! `p1 + p2` is `plus_operand_types.rs`'s one home.

use crate::common;

use common::fixtures::connection;
use common::rows::{
    assert_ce_rejection, assert_ce_rejection_with_params, assert_error_class, refused,
    refused_literal, row_with_params, rows, run, scalar_one,
};
use common::values::{int, list, params, path_shape, string};

use relate::{query_result_to_wire, Value};

const SEED: &str = "CREATE (a:A {n: 1, name: 'a'})-[:R]->(b:B {n: 2})-[:S]->(c:C {n: 3})";
const CONCAT: &str = "MATCH p1 = (:A)-[]->(:B), p2 = (:B)-[]->(:C) RETURN p1 || p2 AS p";

fn seeded() -> relate::Connection {
    let mut conn = connection();
    run(&mut conn, SEED);
    conn
}

#[test]
fn mismatched_path_boundaries_report_gqlstatus_22g0z_without_leaking_properties() {
    let mut conn = connection();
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
        let err = refused_literal(&mut conn, query);
        assert_eq!(
            relate_error::error_info(&err).gql_status,
            "22G0Z",
            "{query}: {err}"
        );
        assert_eq!(
            relate_error::error_info(&err).stage,
            relate_error::ErrorStage::Runtime,
            "{query}: {err}"
        );
        let msg = err.to_string();
        for leaked in ["Malmo", "Atlantis", "Sweden"] {
            assert!(!msg.contains(leaked), "{query} leaked {leaked}: {msg}");
        }
    }
}

#[test]
fn path_concatenation_null_propagation() {
    let mut c = seeded();
    // Path concatenation null propagation: left, right and both nulls.
    for query in [
        "MATCH p = (:A)-[]->(:B) RETURN p || null AS p",
        "MATCH p = (:A)-[]->(:B) RETURN null || p AS p",
        "RETURN null || null AS p",
        // A null mid-chain propagates through the whole chain.
        "MATCH p1 = (:A)-[]->(:B), p2 = (:B)-[]->(:C) RETURN p1 || null || p2 AS p",
        // An OPTIONAL MATCH null right operand propagates per row.
        "MATCH p1 = (a:A)-[]->(:B) OPTIONAL MATCH p2 = (a)-[:NOPE]->(:C) \
         RETURN p1 || p2 AS p",
    ] {
        assert_eq!(scalar_one(&mut c, query), Value::Null, "{query}");
    }
}

#[test]
fn a_concatenated_path_shares_the_boundary_node_once() {
    let mut c = seeded();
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
fn single_node_chaining_and_list_extraction() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE (a:A)-[:R]->(b:B)-[:S]->(c:C)-[:T]->(d:D)",
    );

    // Single-node path on left, right, and both sides.
    let left_single = scalar_one(
        &mut conn,
        "MATCH p1 = (a:A), p2 = (a)-[:R]->(:B)-[:S]->(:C) RETURN p1 || p2 AS p",
    );
    assert_eq!(path_shape(&left_single), (3, 2));

    let right_single = scalar_one(
        &mut conn,
        "MATCH p1 = (:A)-[:R]->(:B)-[:S]->(c:C), p2 = (c) RETURN p1 || p2 AS p",
    );
    assert_eq!(path_shape(&right_single), (3, 2));

    let both_single = scalar_one(&mut conn, "MATCH p1 = (b:B), p2 = (b) RETURN p1 || p2 AS p");
    assert_eq!(path_shape(&both_single), (1, 0));

    // Two single-node paths of the same node produce that node.
    // (Two of different nodes answer the malformed-path row above.)

    // Chained concatenation across three paths.
    let chained = scalar_one(
        &mut conn,
        "MATCH p1 = (:A)-[:R]->(b:B), p2 = (b)-[:S]->(c:C), p3 = (c)-[:T]->(:D) \
         RETURN p1 || p2 || p3 AS p",
    );
    assert_eq!(path_shape(&chained), (4, 3));

    // Path extracted from a list.
    let from_list = scalar_one(
        &mut conn,
        "MATCH p0 = (a:A)-[:R]->(b:B) WITH [a, b, p0] AS x \
         MATCH p1 = (b2:B)-[:S]->(:C) WHERE b2 = x[1] RETURN x[2] || p1 AS p",
    );
    assert_eq!(path_shape(&from_list), (3, 2));

    // Addition of two paths is the `+` rule's compile-time operand
    // sentence — pinned in plus_operand_types.rs, the `+` rule's one
    // home.
}

#[test]
fn a_path_left_makes_the_right_expect_a_path() {
    let mut conn = seeded();
    for (rhs, was) in [
        ("1", "INTEGER"),
        ("'x'", "STRING"),
        ("1 + 1", "INTEGER"),
        ("toUpper('x')", "STRING"),
        ("b.name", "ANY"),
        ("[b]", "LIST<NODE>"),
    ] {
        let statement = format!("MATCH p1 = (a:A)-[:R]->(b:B) RETURN p1 || {rhs} AS p");
        assert_ce_rejection(
            &mut conn,
            &statement,
            &format!("Type mismatch: expected to be PATH but was '{was}'."),
            "TypeError",
        );
    }
}

#[test]
fn a_non_path_left_is_named_against_the_full_signature() {
    let mut conn = seeded();
    for (lhs, was) in [
        ("1", "INTEGER"),
        ("1 + 1", "INTEGER"),
        ("true", "BOOLEAN"),
        ("{a: 1}", "MAP"),
        ("b", "NODE"),
    ] {
        let statement = format!("MATCH p1 = (a:A)-[:R]->(b:B) RETURN {lhs} || p1 AS p");
        assert_ce_rejection(
            &mut conn,
            &statement,
            &format!("Type mismatch: expected to be PATH, STRING or LIST but was '{was}'."),
            "TypeError",
        );
    }
}

#[test]
fn a_property_or_string_left_narrows_the_right_off_path() {
    let mut conn = seeded();
    assert_ce_rejection(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN b.name || p1 AS p",
        "Type mismatch: expected to be STRING or LIST but was 'PATH'.",
        "TypeError",
    );
    assert_ce_rejection(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN 'x' || p1 AS p",
        "Type mismatch: expected to be STRING but was 'PATH'.",
        "TypeError",
    );
    // The list twin.
    assert_ce_rejection(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN [1] || p1 AS p",
        "Type mismatch: expected to be LIST but was 'PATH'.",
        "TypeError",
    );
}

#[test]
fn a_decided_in_signature_left_keeps_its_valid_rights() {
    let mut conn = seeded();
    assert_eq!(
        scalar_one(&mut conn, "RETURN 'a' || 'b' AS s"),
        string("ab")
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN [1] || [2] AS l"),
        list(vec![int(1), int(2)])
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN 'a' || null AS n"),
        Value::Null
    );
    // A string-valued property read beside a string right compiles: the
    // value decides per row.
    assert_eq!(
        rows(&mut conn, "MATCH (a:A) RETURN a.name || '!' AS s"),
        vec![vec![string("a!")]]
    );
}

#[test]
fn a_wrong_typed_parameter_is_named_by_the_parameter_sentence() {
    let mut conn = seeded();
    let err = assert_ce_rejection_with_params(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN p1 || $rhs AS p",
        params(&[("rhs", int(1))]),
        "Invalid input 'INTEGER' for parameter: rhs. Expected to be PATH.",
        "TypeError",
    );
    assert!(!err.to_string().contains("preview feature"), "{err}");
    assert_ce_rejection_with_params(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN $lhs || p1 AS p",
        params(&[("lhs", int(1))]),
        "Invalid input 'INTEGER' for parameter: lhs. Expected to be PATH, STRING or LIST.",
        "TypeError",
    );
    // A string parameter against a path left narrows to the string row.
    assert_ce_rejection_with_params(
        &mut conn,
        "MATCH p1 = (a:A)-[:R]->(b:B) RETURN 'x' || $rhs AS p",
        params(&[("rhs", int(1))]),
        "Invalid input 'INTEGER' for parameter: rhs. Expected to be STRING.",
        "TypeError",
    );
    // A null parameter rescues beside a path left.
    assert_eq!(
        row_with_params(
            &mut conn,
            "MATCH p1 = (a:A)-[:R]->(b:B) RETURN p1 || $rhs AS p",
            params(&[("rhs", Value::Null)]),
        )
        .remove(0),
        Value::Null
    );
}

#[test]
fn a_dynamic_non_path_operand_answers_the_runtime_expected_actual_sentence() {
    let mut conn = seeded();
    // The map holds a path and an integer; the dynamic key hides the
    // value's type from the semantic checker.
    let statement = "MATCH p1 = (a:A)-[:R]->(b:B) \
                     WITH {path: p1, other: 1} AS m \
                     RETURN m[$a] || m[$b] AS p";
    let err = refused(
        &mut conn,
        statement,
        params(&[("a", string("path")), ("b", string("other"))]),
    );
    assert!(
        err.to_string().contains(
            "Expected the value to be of type PATH NOT NULL, but was of type INTEGER NOT NULL"
        ),
        "{err}"
    );
    assert_error_class(&err, "TypeError", statement);
    // A dynamic off-signature left names the full signature.
    let flipped = "MATCH p1 = (a:A)-[:R]->(b:B) \
                   WITH {path: p1, other: true} AS m \
                   RETURN m[$b] || m[$a] AS p";
    let err = refused(
        &mut conn,
        flipped,
        params(&[("a", string("path")), ("b", string("other"))]),
    );
    assert!(
        err.to_string()
            .contains("Expected the value to be of type STRING, LIST or PATH"),
        "{err}"
    );
    assert_error_class(&err, "TypeError", flipped);
}

#[test]
fn a_concatenated_path_filters_and_exports_from_a_subquery() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE (:Person {name: 'Alice'})-[:LIVES_IN]->(:City {name: 'Malmo'})\
                 -[:IS_IN]->(:Country {name: 'Sweden'}), \
         (:Person {name: 'Bob'})-[:LIVES_IN]->(:City {name: 'Atlantis'})",
    );
    // The IS NOT NULL filter keeps the connected city only.
    let cities = rows(
        &mut conn,
        "MATCH p1 = (p:Person)-[:LIVES_IN]->(c:City) \
         OPTIONAL MATCH p2 = (c)-[:IS_IN]->(co:Country) \
         WITH p1, p2, c WHERE (p1 || p2) IS NOT NULL RETURN c.name AS city",
    );
    assert_eq!(cities, vec![vec![string("Malmo")]]);

    // A CALL-importing subquery returns the concatenated path.
    let joined = rows(
        &mut conn,
        "MATCH p1 = (p:Person {name: 'Alice'})-[:LIVES_IN]->(c:City) \
         MATCH p2 = (c)-[:IS_IN]->(co:Country) \
         CALL (p1, p2) { RETURN p1 || p2 AS joined } \
         RETURN joined IS TYPED PATH AS is_path, length(joined) AS len",
    );
    assert_eq!(joined, vec![vec![Value::Bool(true), int(2)]]);
}

#[test]
fn the_joined_path_reads_through_the_path_functions() {
    let mut conn = seeded();
    let r = rows(
        &mut conn,
        "MATCH p1 = (:A)-[:R]->(b:B), p2 = (b)-[:S]->(:C) \
         WITH p1 || p2 AS joined \
         RETURN joined IS TYPED PATH AS is_p, length(joined) AS len, \
                size(nodes(joined)) AS n_cnt, size(relationships(joined)) AS r_cnt",
    );
    assert_eq!(r, vec![vec![Value::Bool(true), int(2), int(3), int(2)]]);
}

#[test]
fn the_rule_reaches_expression_embedded_subquery_bodies() {
    let mut conn = seeded();
    // EXISTS/COUNT/COLLECT bodies are opaque leaves to the scope-ordered
    // walk, so the scoped pass runs each as its own statement: the `||`
    // rule judges their expressions wherever the body sits, the
    // coverage level the env-less battery's statement-node visit held.
    for query in [
        "MATCH (a:A) WHERE EXISTS { MATCH (b:B) RETURN 1 || 'a' AS x } RETURN a",
        "MATCH (a:A) RETURN count { MATCH (b:B) WHERE 1 || 'a' RETURN b } AS c",
        "MATCH (a:A) WHERE EXISTS { MATCH (b:B) MATCH (c:C) WHERE EXISTS { MATCH (d:D) RETURN 1 || 'a' AS x } RETURN c } RETURN a",
    ] {
        assert_ce_rejection(
            &mut conn,
            query,
            "Type mismatch: expected to be PATH, STRING or LIST but was 'INTEGER'.",
            "TypeError",
        );
    }
    // A valid pairing inside an embedded body still runs.
    assert_eq!(
        scalar_one(
            &mut conn,
            "MATCH (a:A) WHERE EXISTS { MATCH (b:B) RETURN 'x' || 'y' AS s } RETURN a.n"
        ),
        int(1)
    );
}

#[test]
fn a_plan_cache_hit_with_a_flipped_concat_parameter_re_compiles() {
    let mut conn = seeded();
    let statement = "MATCH p1 = (a:A)-[:R]->(b:B) RETURN p1 || $rhs AS p";
    // A path-valued parameter compiles and runs — the B-anchored right
    // path joins at p1's boundary node.
    let path = scalar_one(&mut conn, "MATCH p = (b:B)-[:S]->(c:C) RETURN p");
    let good = params(&[("rhs", path.clone())]);
    let first = conn
        .query_with_params(statement, good.clone())
        .expect("a path parameter concatenates");
    assert_eq!(first.plan_cache(), relate::PlanCacheOutcome::Miss);
    // The template hit with the same parameter still answers.
    let second = conn
        .query_with_params(statement, good)
        .expect("the hit with a path parameter concatenates");
    assert_eq!(second.rows.len(), 1);
    // A hit whose parameter kind would flip the scoped rule's verdict
    // must not serve the cached plan: the compile-time parameter
    // rejection answers, not a runtime mismatch.
    let err = conn
        .query_with_params(statement, params(&[("rhs", int(1))]))
        .expect_err("an integer parameter is rejected");
    assert!(
        err.to_string()
            .contains("Invalid input 'INTEGER' for parameter: rhs. Expected to be PATH."),
        "{err}"
    );
    assert_error_class(&err, "TypeError", statement);
}
