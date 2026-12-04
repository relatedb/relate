//! The statically-typed builtin arguments: `toUpper`, `toLower`, their
//! `upper`/`lower` aliases and `char_length` (the literal half, pinned
//! first), plus the families the reference engine also refuses during
//! semantic analysis — the trim family, `split`, `left`/`right`/
//! `substring`, `replace`'s string positions, `normalize`'s input,
//! `size`, the numeric family, `head`/`tail`, the entity-typed
//! `labels`/`startNode`/`endNode`/`nodes`/`relationships`,
//! `toInteger`/`toBoolean` (everything but a list), and `isEmpty` — and
//! the argument shapes beyond the literal: a pattern-bound entity, a
//! variable carrying a statically-known kind, a call's declared return
//! type, and a bound parameter. Live Neo4j 2026.10.1 (`CYPHER 5` and
//! `CYPHER 25`, probed evaluated and never-evaluated) answers every shape
//! here with the compile-time `SyntaxError` `Type mismatch: expected
//! <Expected> but was <Actual>` (22G03) — the parameter form naming the
//! parameter — while an argument only a row decides keeps the runtime
//! type error.

use crate::common;

use common::{connection, err_text, params, scalar_one};
use relate::Value;
use std::collections::BTreeMap;

/// One statement's compile-time verdict: the front's type-mismatch
/// rejection carrying `sentence` (asserted as a substring — the
/// parameter and cache-hit rows quote the sentence while the
/// surrounding wording varies), under the SyntaxError class, with
/// `params` the statement's own bound parameters (empty for the
/// literal rows). The plan-cache suites' hit-veto rows share this one
/// assertion home.
pub(crate) fn assert_compile_time_rejected(
    conn: &mut relate::Connection,
    statement: &str,
    params: &BTreeMap<String, Value>,
    sentence: &str,
) {
    let error = conn
        .query_with_params(statement, params.clone())
        .unwrap_err();
    assert!(
        error.to_string().contains(sentence),
        "{statement}: expected the compile-time sentence `{sentence}`, got: {error}"
    );
    assert_eq!(
        relate::binding_error_metadata(&error).1,
        "SyntaxError",
        "{statement}"
    );
}

/// The acceptance shape: no row ever reaches the call, and the statement
/// is still refused — in every never-evaluated position the clause walk
/// reaches.
#[test]
fn a_never_evaluated_call_is_refused() {
    let mut conn = connection();
    // (query, expected-type phrase, actual kind) — live's own spelling
    // per slot.
    for (query, expected, kind) in [
        ("MATCH (n:Nope) RETURN toUpper(1) AS v", "String", "Integer"),
        (
            "UNWIND [] AS x RETURN toLower(true) AS v",
            "String",
            "Boolean",
        ),
        (
            "RETURN CASE WHEN false THEN upper(1.5) END AS v",
            "String",
            "Float",
        ),
        (
            "RETURN false AND lower(['a']) = 'a' AS v",
            "String",
            "List<String>",
        ),
        ("MATCH (n:Nope) SET n.p = toLower({a: 1})", "String", "Map"),
        (
            "MATCH (n:Nope) CALL { RETURN toUpper(1) AS u } RETURN u",
            "String",
            "Integer",
        ),
        ("EXPLAIN RETURN toUpper(1) AS v", "String", "Integer"),
        (
            "MATCH (n:Nope) RETURN char_length(42) AS v",
            "String",
            "Integer",
        ),
        // The extended families, in the same never-evaluated positions.
        ("MATCH (n:Nope) RETURN trim(1) AS v", "String", "Integer"),
        (
            "MATCH (n:Nope) RETURN split(1, ',') AS v",
            "String",
            "Integer",
        ),
        ("MATCH (n:Nope) RETURN left(1, 1) AS v", "String", "Integer"),
        (
            "MATCH (n:Nope) RETURN replace(1, 'a', 'b') AS v",
            "String",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN normalize(1) AS v",
            "String",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN size(1) AS v",
            "String, Vector or List<T>",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN abs('a') AS v",
            "Float or Integer",
            "String",
        ),
        ("MATCH (n:Nope) RETURN sqrt('a') AS v", "Float", "String"),
        ("MATCH (n:Nope) RETURN head(1) AS v", "List<T>", "Integer"),
        ("MATCH (n:Nope) RETURN tail(1) AS v", "List<T>", "Integer"),
        ("MATCH (n:Nope) RETURN labels(1) AS v", "Node", "Integer"),
        (
            "MATCH (n:Nope) RETURN startNode(1) AS v",
            "Relationship",
            "Integer",
        ),
        ("MATCH (n:Nope) RETURN nodes(1) AS v", "Path", "Integer"),
        (
            "MATCH (n:Nope) RETURN toInteger({a: 1}) AS v",
            "Boolean, Float, Integer or String",
            "Map",
        ),
        (
            "MATCH (n:Nope) RETURN toBoolean(date()) AS v",
            "Boolean, Integer or String",
            "Date",
        ),
        (
            "MATCH (n:Nope) RETURN isEmpty(1) AS v",
            "Map, Node, Relationship, String or List<T>",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN substring(1, 0, 1) AS v",
            "String",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN bTrim(1, 'x') AS v",
            "String",
            "Integer",
        ),
        (
            "MATCH (n:Nope) RETURN sign([1]) AS v",
            "Float or Integer",
            "List<Integer>",
        ),
    ] {
        assert_compile_time_rejected(
            &mut conn,
            query,
            &params(&[]),
            &format!("Type mismatch: expected {expected} but was {kind}"),
        );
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
    for (query, expected, kind) in [
        ("RETURN UPPER(1) AS a", "String", "Integer"),
        ("RETURN LOWER(true) AS a", "String", "Boolean"),
        (
            "RETURN toLower(['ABC']) AS lowered",
            "String",
            "List<String>",
        ),
        ("RETURN UPPER([1, 2, 3]) AS a", "String", "List<Integer>"),
        ("RETURN LOWER({a: 1}) AS a", "String", "Map"),
        ("RETURN UPPER(3.14) AS a", "String", "Float"),
        ("RETURN toUpper(1 + 2) AS v", "String", "Integer"),
        ("RETURN tOuPpEr(1 = 1) AS v", "String", "Boolean"),
        ("RETURN trim([1]) AS v", "String", "List<Integer>"),
        ("RETURN lTrim(true) AS v", "String", "Boolean"),
        ("RETURN bTrim('x', [1]) AS v", "String", "List<Integer>"),
        (
            "RETURN split('a', [1]) AS v",
            "String or List<String>",
            "List<Integer>",
        ),
        ("RETURN split(1, ',') AS v", "String", "Integer"),
        ("RETURN left('a', 'b') AS v", "Integer", "String"),
        ("RETURN left('a', 1.5) AS v", "Integer", "Float"),
        ("RETURN substring('a', 'b', 1) AS v", "Integer", "String"),
        ("RETURN ceil(true) AS v", "Float", "Boolean"),
        ("RETURN floor(true) AS v", "Float", "Boolean"),
        ("RETURN round(true) AS v", "Float", "Boolean"),
        ("RETURN endNode([1]) AS v", "Relationship", "List<Integer>"),
        ("RETURN relationships('a') AS v", "Path", "String"),
    ] {
        assert_compile_time_rejected(
            &mut conn,
            query,
            &params(&[]),
            &format!("Type mismatch: expected {expected} but was {kind}"),
        );
    }
}

/// The entity arguments: a pattern-bound node, relationship or path —
/// and one carried through a WITH alias — is statically known, so live
/// refuses it during semantic analysis whatever the row count.
#[test]
fn entity_arguments_are_refused_at_compile_time() {
    let mut conn = connection();
    conn.execute("CREATE (a:Item)-[:REL]->(b:Item2)").unwrap();
    for (query, sentence) in [
        (
            "MATCH (n:Item) RETURN toUpper(n) AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH ()-[r:REL]->() RETURN toUpper(r) AS v",
            "Type mismatch: expected String but was Relationship",
        ),
        (
            "MATCH p=(n:Item)-[r:REL]->(m) RETURN LOWER(p) AS v",
            "Type mismatch: expected String but was Path",
        ),
        (
            "MATCH (n:Item) WITH n AS w RETURN toUpper(w) AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH ()-[r:REL]->() RETURN labels(r) AS v",
            "Type mismatch: expected Node but was Relationship",
        ),
        (
            "MATCH (n:Item) RETURN nodes(n) AS v",
            "Type mismatch: expected Path but was Node",
        ),
        (
            "MATCH (n:Item) RETURN startNode(n) AS v",
            "Type mismatch: expected Relationship but was Node",
        ),
        (
            "MATCH (n:Item) RETURN size(n) AS v",
            "Type mismatch: expected String, Vector or List<T> but was Node",
        ),
        (
            "MATCH (n:Item) RETURN split(n, ',') AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH (n:Item) RETURN left(n, 1) AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH (n:Item) RETURN replace(n, 'x', 'y') AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH (n:Item) RETURN normalize(n) AS v",
            "Type mismatch: expected String but was Node",
        ),
        (
            "MATCH (n:Item) RETURN abs(n) AS v",
            "Type mismatch: expected Float or Integer but was Node",
        ),
        (
            "MATCH (n:Item) RETURN toInteger(n) AS v",
            "Type mismatch: expected Boolean, Float, Integer or String but was Node",
        ),
        (
            "MATCH p=(n:Item)-[r:REL]->(m) RETURN toUpper(nodes(p)) AS v",
            "Type mismatch: expected String but was List<Node>",
        ),
        (
            "MATCH p=(n:Item)-[r:REL]->(m) RETURN head(p) AS v",
            "Type mismatch: expected List<T> but was Path",
        ),
    ] {
        assert_compile_time_rejected(&mut conn, query, &params(&[]), sentence);
    }
}

/// A variable carrying a statically-known kind — a WITH/LET projection,
/// an UNWIND/FOR element from a homogeneous list, a CALL subquery's
/// export — and a call's declared return type are compile-time facts of
/// the statement, refused like a literal (live probes 2026.10.1).
#[test]
fn statically_known_variables_and_call_returns_are_refused() {
    let mut conn = connection();
    for (query, sentence) in [
        (
            "WITH 1 AS x RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "UNWIND [true] AS x RETURN upper(x) AS v",
            "Type mismatch: expected String but was Boolean",
        ),
        (
            "UNWIND [1, 2] AS x RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "FOR t IN [1] RETURN toUpper(t) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "WITH [1] AS x RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was List<Integer>",
        ),
        (
            "WITH {a: 1} AS x RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was Map",
        ),
        (
            "WITH 1 AS x WITH x AS y RETURN toUpper(y) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "WITH 1 AS x RETURN toUpper(x + 1) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "CALL { RETURN 1 AS x } RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "WITH 1 AS x RETURN size(x) AS v",
            "Type mismatch: expected String, Vector or List<T> but was Integer",
        ),
        (
            "WITH 'a' AS x RETURN abs(x) AS v",
            "Type mismatch: expected Float or Integer but was String",
        ),
        (
            "WITH 1 AS x RETURN head(x) AS v",
            "Type mismatch: expected List<T> but was Integer",
        ),
        // The declared return types: the temporal family, the fixed
        // scalars, and the element-decorated list returns.
        (
            "RETURN toUpper(date()) AS v",
            "Type mismatch: expected String but was Date",
        ),
        (
            "RETURN toUpper(duration('P1D')) AS v",
            "Type mismatch: expected String but was Duration",
        ),
        (
            "RETURN toUpper(date('2020-01-01')) AS v",
            "Type mismatch: expected String but was Date",
        ),
        (
            "RETURN toUpper(e()) AS v",
            "Type mismatch: expected String but was Float",
        ),
        (
            "RETURN abs(toString(1)) AS v",
            "Type mismatch: expected Float or Integer but was String",
        ),
        (
            "RETURN toUpper(char_length('a')) AS v",
            "Type mismatch: expected String but was Integer",
        ),
        (
            "RETURN toUpper(toBoolean('true')) AS v",
            "Type mismatch: expected String but was Boolean",
        ),
        (
            "MATCH (n:Item) RETURN toUpper(labels(n)) AS v",
            "Type mismatch: expected String but was List<String>",
        ),
        (
            "RETURN substring('abcdef', date('2020-01-01')) AS v",
            "Type mismatch: expected Integer but was Date",
        ),
        (
            "RETURN toInteger(date()) AS v",
            "Type mismatch: expected Boolean, Float, Integer or String but was Date",
        ),
        (
            "WITH date() AS x RETURN toUpper(x) AS v",
            "Type mismatch: expected String but was Date",
        ),
        // The recorded exclusions keep their runtime answers: the
        // reference does not statically know `timestamp()`, `reverse`
        // admits a string or a list, and `head`'s return depends on its
        // argument.
        // (asserted in the runtime test below)
    ] {
        assert_compile_time_rejected(&mut conn, query, &params(&[]), sentence);
    }
}

/// A caller-supplied parameter value is a compile-time constant: the
/// rejection names the parameter (live's parameter sentence), a list
/// renders `List<T>`, a map the `Map, Node or Relationship` union the
/// reference derives for the shape, and a parameter's value reaching the
/// call through a variable keeps the plain sentence.
#[test]
fn bound_parameters_are_refused_with_the_parameter_sentence() {
    let mut conn = connection();
    for (statement, bound, sentence) in [
        (
            "RETURN toUpper($p) AS v",
            vec![("p", Value::Int(1))],
            "Type mismatch for parameter 'p': expected String but was Integer",
        ),
        (
            "RETURN toUpper($p) AS v",
            vec![("p", Value::Bool(true))],
            "Type mismatch for parameter 'p': expected String but was Boolean",
        ),
        (
            "RETURN toUpper($p) AS v",
            vec![("p", Value::List(vec![Value::Int(1)].into()))],
            "Type mismatch for parameter 'p': expected String but was List<T>",
        ),
        (
            "RETURN toUpper($p) AS v",
            vec![("p", Value::Map(Default::default()))],
            "Type mismatch for parameter 'p': expected String but was Map, Node or Relationship",
        ),
        (
            "RETURN abs($p) AS v",
            vec![("p", Value::String("a".into()))],
            "Type mismatch for parameter 'p': expected Float or Integer but was String",
        ),
        (
            "RETURN head($p) AS v",
            vec![("p", Value::String("a".into()))],
            "Type mismatch for parameter 'p': expected List<T> but was String",
        ),
        (
            "RETURN left($s, $n) AS v",
            vec![
                ("s", Value::String("a".into())),
                ("n", Value::String("b".into())),
            ],
            "Type mismatch for parameter 'n': expected Integer but was String",
        ),
        (
            "WITH $p AS x RETURN toUpper(x) AS v",
            vec![("p", Value::Int(1))],
            "Type mismatch: expected String but was Integer",
        ),
    ] {
        assert_compile_time_rejected(&mut conn, statement, &params(&bound), sentence);
    }
    // A parameter of an admitted kind keeps its answer.
    let admitted = common::run_with_params(
        &mut conn,
        "RETURN toUpper($p) AS v",
        params(&[("p", Value::String("a".into()))]),
    );
    assert_eq!(admitted.rows, vec![vec![Value::String("A".into())]]);
}

/// An argument whose type only a row decides keeps the runtime type
/// error when a row evaluates it — a stored property, a heterogeneous
/// UNWIND source, a parameter-driven UNWIND — and over an empty pipeline
/// answers no rows. The recorded per-row families stay per-row: a list
/// into `toInteger()`/`toBoolean()`, `reverse`, `timestamp()`.
#[test]
fn runtime_typed_arguments_keep_the_runtime_type_error() {
    let mut conn = connection();
    conn.execute("CREATE (:Item {p: 1})").unwrap();
    for query in [
        "MATCH (n:Item) RETURN toUpper(n.p) AS v",
        "UNWIND [1, 'a'] AS x RETURN toUpper(x) AS v",
        "UNWIND [1, null] AS x RETURN toUpper(x) AS v",
        "RETURN toUpper(coalesce(1, 2)) AS v",
        "RETURN toUpper(head([1])) AS v",
    ] {
        let error = conn.query(query).unwrap_err();
        assert_eq!(error.to_string(), "type error: expected string", "{query}");
        assert_eq!(
            relate::binding_error_metadata(&error).1,
            "TypeError",
            "{query}"
        );
    }
    // The per-row families live pins.
    for (query, message) in [
        ("RETURN toInteger([1]) AS v", "toInteger()"),
        ("RETURN toBoolean([1]) AS v", "toBoolean()"),
        ("RETURN reverse(1) AS v", "STRING or LIST<ANY>"),
        ("RETURN toUpper(timestamp()) AS v", "expected string"),
    ] {
        let text = err_text(conn.query(query));
        assert!(text.contains(message), "{query}: {text}");
        assert!(text.starts_with("type error"), "{query}: {text}");
    }
    // A parameter-driven UNWIND answers per row, and a null parameter
    // propagates.
    conn.query_with_params(
        "UNWIND $l AS x RETURN toUpper(x) AS v",
        params(&[("l", Value::List(vec![Value::Int(1)].into()))]),
    )
    .unwrap_err();
    assert_eq!(
        scalar_one(&mut conn, "RETURN toUpper(null) AS v"),
        Value::Null
    );
    for query in [
        "MATCH (n:Nope) RETURN toUpper(n.p) AS v",
        "MATCH (n:Nope) WITH n, n.p AS x RETURN toLower(x) AS v",
        "MATCH (n:Nope) UNWIND [n.p] AS x RETURN toUpper(x) AS v",
    ] {
        assert!(common::rows(&mut conn, query).is_empty(), "{query}");
    }
}

/// The accepted inputs keep their answers: a STRING, a NULL, a
/// concatenation the static rule types STRING, and the numeric
/// subsumption an INTEGER literal carries into a FLOAT-expecting slot.
#[test]
fn admitted_arguments_keep_their_answers() {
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
    assert_eq!(
        scalar_one(&mut conn, "RETURN sqrt(4) AS v"),
        Value::Float(2.0)
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN ceil(1) AS v"),
        Value::Float(1.0)
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN split('a', ['a', 'b']) AS v"),
        Value::List(vec![Value::String("".into()), Value::String("".into())].into())
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN head([1]) AS v"),
        Value::Int(1)
    );
    assert_eq!(
        scalar_one(&mut conn, "RETURN isEmpty([1]) AS v"),
        Value::Bool(false)
    );
    assert!(common::rows(&mut conn, "MATCH (n:Nope) RETURN upper('x') AS v").is_empty());
}

/// A wrong argument count is still the arity rule's rejection, and it
/// wins over the argument's type — live reports the count first
/// (`toUpper(1, 2)` is "Too many parameters"); the count ownership
/// itself is unchanged (the planner's and executor's tables, including
/// the recorded 1-argument `left`/`right` default deviation).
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
