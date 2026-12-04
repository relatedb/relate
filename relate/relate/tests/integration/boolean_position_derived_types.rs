//! A boolean position (a `WHERE` root, a boolean-operator operand) whose
//! operand's result type semantic analysis decides — a builtin call's
//! declared return, an arithmetic result, a union over operands of
//! unknown type — is the compile-time `Type mismatch: expected Boolean
//! but was <Type>` the reference engine reports, even when no row ever
//! reaches the predicate. Before, a zero-row `MATCH` (or a null operand)
//! hid the mismatch and the statement answered no rows. The literal and
//! temporal rules' pins live in `boolean_operand_types.rs`; the
//! list rule's in `predicate_list_coercion.rs`.

use crate::common;

use common::{connection, error_class_literal, refused_literal, rows};

/// The pinned sentence, hand-spelled once (a pin never composes its
/// expectation from the production helper it pins).
fn pinned(kind: &str) -> String {
    format!("Type mismatch: expected Boolean but was {kind}")
}

/// The repro shapes, over a graph holding one unnamed `:Person` and no
/// `:Movie`: every predicate rejects at compile time, naming its derived
/// type — the union spelled as the reference engine spells it — under
/// the SyntaxError class.
#[test]
fn derived_non_boolean_predicates_reject_on_a_zero_row_match() {
    let mut conn = connection();
    conn.query("CREATE (frank:Person)").unwrap();
    for (statement, kind) in [
        (
            "MATCH (n:Person {name:'nobody'}) WHERE size(n.name) RETURN n",
            "Integer",
        ),
        ("MATCH (n:Movie) WHERE toInteger('Bob') RETURN n", "Integer"),
        (
            "MATCH (n:Movie) WHERE (2.0 / 7) * toInteger('Bob') RETURN n",
            "Float",
        ),
        (
            "MATCH (n:Movie) WHERE null * 2 RETURN n",
            "Float, Integer or Duration",
        ),
        // The neighbors: the other declared returns, the arithmetic
        // unions, constant arithmetic the planner's literal rule misses.
        ("MATCH (n:Movie) WHERE toString(1) RETURN n", "String"),
        ("MATCH (n:Movie) WHERE toFloat(1) RETURN n", "Float"),
        ("MATCH (n:Movie) WHERE randomUUID() RETURN n", "String"),
        ("MATCH (n:Movie) WHERE char_length('a') RETURN n", "Integer"),
        ("MATCH (n:Movie) WHERE 1 + 1 RETURN n", "Integer"),
        ("MATCH (n:Movie) WHERE 'x' + 1 RETURN n", "String"),
        (
            "MATCH (n:Movie) WHERE null * 2.0 RETURN n",
            "Float or Duration",
        ),
        (
            "MATCH (n:Movie) WHERE null - 2 RETURN n",
            "Float or Integer",
        ),
        (
            "MATCH (n:Movie) WHERE null % 2 RETURN n",
            "Float or Integer",
        ),
        ("MATCH (n:Movie) WHERE null ^ 2 RETURN n", "Float"),
        (
            "MATCH (n:Movie) WHERE n.x * 2 RETURN n",
            "Float, Integer or Duration",
        ),
        ("MATCH (n:Movie) WHERE -n.x RETURN n", "Float or Integer"),
        (
            "MATCH (n:Movie) WHERE null * duration('P1D') RETURN n",
            "Duration",
        ),
        ("WITH 1 AS x WHERE size('a') RETURN x", "Integer"),
        // The boolean operators' operands, the absorbing constant included.
        ("MATCH (n:Movie) WHERE NOT size('a') RETURN n", "Integer"),
        (
            "MATCH (n:Movie) WHERE true OR n.x * 2 RETURN n",
            "Float, Integer or Duration",
        ),
        ("RETURN size('a') OR true AS c", "Integer"),
    ] {
        let err = refused_literal(&mut conn, statement).to_string();
        let want = pinned(kind);
        assert!(
            err.ends_with(&want),
            "`{statement}` must carry `{want}`, got {err}"
        );
        assert_eq!(
            error_class_literal(&mut conn, statement),
            "SyntaxError",
            "`{statement}`"
        );
    }
}

/// The controls: boolean predicates answer, and the shapes the reference
/// engine accepts statically (an undeclared return, a property read, a
/// `+` over an unknown operand, `reverse(1)` behind a zero-row match)
/// keep their row answers.
#[test]
fn boolean_and_statically_undecided_predicates_keep_their_answers() {
    let mut conn = connection();
    conn.query("CREATE (:Person {name: 'Frank'}), (:Person)")
        .unwrap();
    for (statement, count) in [
        ("MATCH (n:Person) WHERE size(n.name) > 0 RETURN n", 1),
        ("MATCH (n:Person) WHERE n.name IS NOT NULL RETURN n", 1),
        ("MATCH (n:Person) WHERE true RETURN n", 2),
        ("MATCH (n:Person) WHERE toBoolean('true') RETURN n", 2),
        ("MATCH (n:Person) WHERE toInteger('1') = 1 RETURN n", 2),
        ("MATCH (n:Movie) WHERE n.name RETURN n", 0),
        ("MATCH (n:Movie) WHERE timestamp() RETURN n", 0),
        ("MATCH (n:Movie) WHERE null + 2 RETURN n", 0),
        ("MATCH (n:Movie) WHERE n.x + 1 RETURN n", 0),
        (
            "MATCH (n:Person {name:'nobody'}) WHERE reverse(1) IN ['x'] RETURN n",
            0,
        ),
    ] {
        assert_eq!(rows(&mut conn, statement).len(), count, "`{statement}`");
    }
    // A projection is no boolean position.
    assert_eq!(rows(&mut conn, "RETURN null * 2 AS v").len(), 1);
}

/// The roots another rule answers first keep their sentence: a bare
/// literal is the planner's own rejection, and an aggregating call is
/// the aggregation-in-WHERE rejection the reference engine reports
/// before any type mismatch.
#[test]
fn roots_owned_by_another_rule_keep_their_sentence() {
    let mut conn = connection();
    for (statement, want) in [
        (
            "MATCH (n:Movie) WHERE 1 RETURN n",
            "predicate requires a boolean",
        ),
        (
            "MATCH (n) WHERE count(n) RETURN n",
            "aggregations are not allowed in WHERE",
        ),
    ] {
        let err = refused_literal(&mut conn, statement).to_string();
        assert!(err.contains(want), "`{statement}`: {err}");
    }
}

/// A call's own arity or argument rejection comes first: the reference
/// engine types the operand bottom-up, so a malformed call in a boolean
/// position answers its own error, not the boolean mismatch its declared
/// return would raise — the derived-type and list rules alike.
#[test]
fn a_malformed_call_answers_its_own_rejection_first() {
    let mut conn = connection();
    for (statement, want) in [
        (
            "MATCH (n) WHERE size() RETURN n",
            "InvalidNumberOfArguments",
        ),
        (
            "MATCH (n) WHERE char_length(42) RETURN n",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "MATCH (n) WHERE toUpper(1) RETURN n",
            "Type mismatch: expected String but was Integer",
        ),
        // A malformed list-returning call: its own arity error, never
        // the list-coercion rejection its declared return would raise.
        (
            "MATCH (n) WHERE tail() RETURN n",
            "InvalidNumberOfArguments",
        ),
        (
            "MATCH (n) WHERE tail([1], [2]) RETURN n",
            "InvalidNumberOfArguments",
        ),
        (
            "MATCH (n) WHERE split('a') RETURN n",
            "InvalidNumberOfArguments",
        ),
        (
            "MATCH (n) WHERE labels() RETURN n",
            "InvalidNumberOfArguments",
        ),
    ] {
        let err = refused_literal(&mut conn, statement).to_string();
        assert!(err.contains(want), "`{statement}`: {err}");
    }
}
