//! The `toString()` display form (the cypher-shell rendering): the value
//! tree's display pins — the Neo4j-probed table, the special-name
//! quoting, the Unicode map-key gate, and the bare path chain.
//! Extracted from `tests.rs` for the file-size rule (the
//! `pretty_tests.rs` / `depth_tests.rs` precedent).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::test_support::value_map;
use super::*;

/// A node value carrying `labels` and no properties — the display tests'
/// one node builder.
fn node_display_value(labels: &[&str]) -> Value {
    Value::from_node(Node::new(
        1,
        Arc::new(labels.iter().map(|l| (*l).to_string()).collect()),
        crate::PropertyMap::share(BTreeMap::new()),
    ))
}

/// A relationship value of `rel_type` between node ids 1 and 3, no
/// properties — the display tests' one relationship builder.
fn rel_display_value(rel_type: &str) -> Value {
    Value::from_relationship(Relationship::new(
        2,
        1,
        3,
        rel_type.into(),
        crate::PropertyMap::share(BTreeMap::new()),
    ))
}

// CIP-271: the toString() display form, pinned against Neo4j 2026.09.0
// probes (unquoted strings, sorted map keys, recursive rendering).
#[test]
fn to_display_string_matches_neo4j_2026_09() {
    let cases: Vec<(Value, &str)> = vec![
        (
            value_map(&[
                ("a", Value::Int(1)),
                ("b", Value::String("x y".into())),
                ("c", Value::List(vec![Value::Int(1), Value::Int(2)].into())),
                ("d", value_map(&[("e", Value::Bool(true))])),
            ]),
            "{a: 1, b: x y, c: [1, 2], d: {e: true}}",
        ),
        // Sorted key order regardless of construction order.
        (
            value_map(&[("z", Value::Int(1)), ("a", Value::Int(2))]),
            "{a: 2, z: 1}",
        ),
        (Value::map(BTreeMap::new()), "{}"),
        (Value::List(vec![].into()), "[]"),
        (
            Value::List(vec![Value::Int(1), Value::Null, Value::String("a".into())].into()),
            "[1, null, a]",
        ),
        (Value::Float(1.0), "1.0"),
        (Value::Float(1.5), "1.5"),
        // A point renders the CRS name and float coordinates (the harness's
        // `toString(point())` and `'hi' + point(...)` pins).
        (
            Value::point(PointValue::cartesian_2d(1.0, 2.5)),
            "point({x: 1.0, y: 2.5, crs: 'cartesian'})",
        ),
        (
            Value::point(PointValue::cartesian_3d(0.0, 4.0, 1.5)),
            "point({x: 0.0, y: 4.0, z: 1.5, crs: 'cartesian-3d'})",
        ),
        (
            Value::point(PointValue::wgs84_2d(-73.9857, 40.7484)),
            "point({x: -73.9857, y: 40.7484, crs: 'wgs-84'})",
        ),
        (Value::Null, "null"),
        (Value::Bool(true), "true"),
        (node_display_value(&["X"]), "(:X)"),
        (rel_display_value("REL"), "[:REL]"),
        // A vector renders as its value constructor: the coordinate type is
        // `vector()`'s argument, never a `NOT NULL` type expression
        // (TypeConversion4 [3], StringInterpolation [1.10]).
        (
            Value::vector(VectorCoordKind::Int8, VectorCoords::from_int(vec![1, 2])),
            "vector([1, 2], 2, INTEGER8)",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(input.to_display_string(), expected, "input {input:?}");
    }
}

// CIP-271: labels print alphabetically, and every name position whose
// spelling is not a plain identifier is backticked — the labels/types/keys
// of the spec's worked examples.
#[test]
fn to_display_string_quotes_special_names_and_sorts_labels() {
    // A node created as (:B:A:`special label`) renders sorted, with only the
    // name that needs escaping quoted.
    assert_eq!(
        node_display_value(&["B", "A", "special label"]).to_display_string(),
        "(:A:B:`special label`)"
    );
    assert_eq!(node_display_value(&["X"]).to_display_string(), "(:X)");
    assert_eq!(
        rel_display_value("REL TYPE").to_display_string(),
        "[:`REL TYPE`]"
    );
    // A map prints sorted, and only the keys outside the plain identifier
    // shape are backticked.
    let quoted = value_map(&[
        ("first name", Value::String("Alice".into())),
        ("123", Value::String("digit key".into())),
        ("a.b", Value::String("dot".into())),
        ("z", Value::Int(1)),
    ]);
    assert_eq!(
        quoted.to_display_string(),
        "{`123`: digit key, `a.b`: dot, `first name`: Alice, z: 1}"
    );
}

// The display walk's map-key gate is the lexer's own unquoted-identifier
// shape (ADR-0182), not the ASCII one: Neo4j 2027.01 renders
// `toString({`日本語`: 2})` as `{日本語: 2}`, while every key the ASCII
// gate already backticks — a digit start, a hyphen, a space — stays
// backticked there too (the issue's controls).
#[test]
fn to_display_string_writes_a_unicode_map_key_bare() {
    assert_eq!(
        value_map(&[("日本語", Value::Int(2))]).to_display_string(),
        "{日本語: 2}"
    );
    assert_eq!(
        value_map(&[("café", Value::Int(1))]).to_display_string(),
        "{café: 1}"
    );
    // The issue's controls: keys that need quoting are written alike.
    assert_eq!(
        value_map(&[("k-1", Value::Int(1)), ("a", Value::Int(2))]).to_display_string(),
        "{a: 2, `k-1`: 1}"
    );
    // Mixed: one Unicode identifier key bare beside an ASCII-special one.
    assert_eq!(
        value_map(&[("日本語", Value::Int(2)), ("a b", Value::Int(3))]).to_display_string(),
        "{`a b`: 3, 日本語: 2}"
    );
    // Outside the lexer's unquoted classes (supplementary plane): quoted.
    assert_eq!(
        value_map(&[("\u{1D400}", Value::Int(1))]).to_display_string(),
        "{`\u{1D400}`: 1}"
    );
    // The walk's other name positions pin the deliberate split the Map
    // arm's comment records: labels and relationship types keep the ASCII
    // gate, so a non-ASCII one backticks there — pending a live probe
    // that writes it bare.
    assert_eq!(
        node_display_value(&["日本語"]).to_display_string(),
        "(:`日本語`)"
    );
    assert_eq!(
        rel_display_value("タイプ").to_display_string(),
        "[:`タイプ`]"
    );
}

// `toString(path)` is the bare traversal chain — no enclosing `<…>` and
// no properties — while the round-trippable literal keeps both. Verified
// against Neo4j 2026.10.1:
// `toString(p)` of (:A {name:'a'})-[:FIRST]->(:B)<-[:SECOND]-(:C) is
// `(:A)-[:FIRST]->(:B)<-[:SECOND]-(:C)`.
#[test]
fn to_display_string_of_a_path_is_the_bare_traversal_chain() {
    let node = |id, label: &str| {
        Node::new(
            id,
            Arc::new(vec![label.into()]),
            crate::PropertyMap::share(BTreeMap::from([(
                "name".into(),
                Value::String(label.to_ascii_lowercase().into()),
            )])),
        )
    };
    let rel = |id, start, end, ty: &str| {
        Relationship::new(
            id,
            start,
            end,
            ty.into(),
            crate::PropertyMap::share(BTreeMap::from([("w".into(), Value::Int(1))])),
        )
    };
    // The second relationship is traversed backwards.
    let path = Value::from_path(Path {
        nodes: vec![node(1, "A"), node(2, "B"), node(3, "C")],
        rels: vec![rel(10, 1, 2, "FIRST"), rel(11, 3, 2, "SECOND")],
    });
    assert_eq!(
        path.to_display_string(),
        "(:A)-[:FIRST]->(:B)<-[:SECOND]-(:C)"
    );
    assert_eq!(
        path.to_cypher_literal(),
        "<(:A {name: 'a'})-[:FIRST {w: 1}]->(:B {name: 'b'})<-[:SECOND {w: 1}]-(:C {name: 'c'})>"
    );
    // A zero-length path is its single node.
    let single = Value::from_path(Path {
        nodes: vec![node(1, "A")],
        rels: vec![],
    });
    assert_eq!(single.to_display_string(), "(:A)");
    // `toStringList([path])` renders the same bare chain.
    let list = Value::List(vec![path].into());
    assert_eq!(
        list.to_display_string(),
        "[(:A)-[:FIRST]->(:B)<-[:SECOND]-(:C)]"
    );
}
