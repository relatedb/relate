//! The statically-typed STRING inputs: `toUpper`, `toLower`, their
//! `upper`/`lower` aliases and `char_length` reject a statically-known
//! non-string argument when the statement compiles, so an empty pipeline
//! can no longer answer no rows for a call the reference engine refuses.
//! Live Neo4j 2026.10.2 (`CYPHER 5` and `CYPHER 25`, probed evaluated and
//! never-evaluated) answers every literal shape here with the compile-time
//! `SyntaxError` `Type mismatch: expected String but was Integer` (22G03)
//! — the aliases included — while an argument only a row decides keeps the
//! runtime type error.

use crate::common;

use common::{connection, err_text, params, scalar_one};
use relate::{PlanCacheOutcome, Value};

/// One statement's compile-time verdict: the front's type-mismatch
/// rejection naming `kind`, under the SyntaxError class.
fn assert_compile_time_mismatch(conn: &mut relate::Connection, query: &str, kind: &str) {
    let error = conn.query(query).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("syntax error: InvalidArgumentType: Type mismatch: expected String but was {kind}"),
        "{query}"
    );
    assert_eq!(
        relate::binding_error_metadata(&error).1,
        "SyntaxError",
        "{query}"
    );
}

/// The acceptance shape: no row ever reaches the call, and the statement
/// is still refused — in every never-evaluated position the clause walk
/// reaches.
#[test]
fn a_never_evaluated_call_is_refused() {
    let mut conn = connection();
    for (query, kind) in [
        ("MATCH (n:Nope) RETURN toUpper(1) AS v", "Integer"),
        ("UNWIND [] AS x RETURN toLower(true) AS v", "Boolean"),
        ("RETURN CASE WHEN false THEN upper(1.5) END AS v", "Float"),
        ("RETURN false AND lower(['a']) = 'a' AS v", "List"),
        ("MATCH (n:Nope) SET n.p = toLower({a: 1})", "Map"),
        (
            "MATCH (n:Nope) CALL { RETURN toUpper(1) AS u } RETURN u",
            "Integer",
        ),
        ("EXPLAIN RETURN toUpper(1) AS v", "Integer"),
        ("MATCH (n:Nope) RETURN char_length(42) AS v", "Integer"),
    ] {
        assert_compile_time_mismatch(&mut conn, query, kind);
    }
}

/// The evaluated spellings the earlier engine refused only at runtime —
/// the aliases' `UPPER(1)` / `LOWER(true)` and `toLower(['ABC'])` among
/// them — are the same compile-time rejection: live answers them at
/// compile time too, so no spelling keeps a runtime type error for a
/// literal.
#[test]
fn every_spelling_refuses_a_literal_of_another_type() {
    let mut conn = connection();
    for (query, kind) in [
        ("RETURN UPPER(1) AS a", "Integer"),
        ("RETURN LOWER(true) AS a", "Boolean"),
        ("RETURN toLower(['ABC']) AS lowered", "List"),
        ("RETURN UPPER([1, 2, 3]) AS a", "List"),
        ("RETURN LOWER({a: 1}) AS a", "Map"),
        ("RETURN UPPER(3.14) AS a", "Float"),
        ("RETURN toUpper(1 + 2) AS v", "Integer"),
        ("RETURN tOuPpEr(1 = 1) AS v", "Boolean"),
    ] {
        assert_compile_time_mismatch(&mut conn, query, kind);
    }
}

/// An argument whose type only a row decides keeps the runtime type error
/// when a row evaluates it — a stored property, a caller's parameter, a
/// projected variable — and over an empty pipeline answers no rows.
#[test]
fn runtime_typed_arguments_keep_the_runtime_type_error() {
    let mut conn = connection();
    conn.execute("CREATE (:Item {p: 1})").unwrap();
    for query in [
        "MATCH (n:Item) RETURN toUpper(n.p) AS v",
        "WITH 1 AS x RETURN toLower(x) AS v",
        "UNWIND [true] AS x RETURN upper(x) AS v",
    ] {
        let error = conn.query(query).unwrap_err();
        assert_eq!(error.to_string(), "type error: expected string", "{query}");
        assert_eq!(
            relate::binding_error_metadata(&error).1,
            "TypeError",
            "{query}"
        );
    }
    let error = conn
        .query_with_params("RETURN toUpper($p) AS v", params(&[("p", Value::Int(1))]))
        .unwrap_err();
    assert_eq!(relate::binding_error_metadata(&error).1, "TypeError");
    for query in [
        "MATCH (n:Nope) RETURN toUpper(n.p) AS v",
        "MATCH (n:Nope) WITH n, 1 AS x RETURN toLower(x) AS v",
    ] {
        assert!(common::rows(&mut conn, query).is_empty(), "{query}");
    }
}

/// The accepted inputs keep their answers: a STRING, a NULL, and a
/// concatenation the static rule types STRING.
#[test]
fn string_and_null_arguments_keep_their_answers() {
    let mut conn = connection();
    assert_eq!(
        scalar_one(&mut conn, "RETURN toUpper('abc') AS v"),
        Value::String("ABC".into())
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN LOWER('A' + 1) AS v"),
        Value::String("a1".into())
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN toLower(null) AS v"),
        Value::Null
    );
    assert!(common::rows(&mut conn, "MATCH (n:Nope) RETURN upper('x') AS v").is_empty());
}

/// The plan cache's literal templates never smuggle a mistyped literal
/// past the rule: once the STRING spelling's template is cached (its
/// repeat is a cache hit), the same statement with an integer literal is
/// still refused — evaluated and never-evaluated alike.
#[test]
fn a_cached_template_does_not_admit_a_mistyped_literal() {
    let mut conn = connection();
    for (valid, mistyped) in [
        ("RETURN toUpper('a') AS v", "RETURN toUpper(1) AS v"),
        (
            "MATCH (n:Nope) RETURN toLower('a') AS v",
            "MATCH (n:Nope) RETURN toLower(1) AS v",
        ),
    ] {
        common::run(&mut conn, valid);
        assert_eq!(
            common::run(&mut conn, valid).plan_cache(),
            PlanCacheOutcome::HitRawFastPath,
            "{valid}: the template is cached"
        );
        assert_compile_time_mismatch(&mut conn, mistyped, "Integer");
    }
}

/// A wrong argument count is still the compile-time arity rejection, and
/// it wins over the argument's type — live reports the count first
/// (`toUpper(1, 2)` is "Too many parameters").
#[test]
fn arity_is_decided_before_the_argument_type() {
    let mut conn = connection();
    for query in [
        "MATCH (n:Nope) RETURN toUpper(1, 2) AS v",
        "MATCH (n:Nope) RETURN UPPER() AS v",
    ] {
        let text = err_text(conn.query(query));
        assert!(text.contains("InvalidNumberOfArguments"), "{query}: {text}");
    }
}
