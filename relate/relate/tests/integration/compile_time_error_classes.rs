//! Compile-time static rejections carry Neo4j's SyntaxError class.
//!
//! Live Neo4j (2026.10.1, probed 2026-11-10) rejects a statement whose
//! literal argument types — or literal values — are statically invalid during
//! semantic analysis and reports `Neo.ClientError.Statement.SyntaxError`. A
//! value whose type is only known per row keeps the runtime TypeError class.
//! These rows pin one statement per family the front end decides. The file
//! also pins each rule's negative boundary once — the operand shapes the
//! rule must leave answering — because a class pin alone cannot catch a
//! rule grown past its boundary.

use crate::common;

use common::builtin_arguments::{assert_compile_time_rejected, param_type_mismatch, type_mismatch};
use common::fixtures::connection;
use common::rows::{assert_ce_rejection, error_class_literal, refused_literal, run, scalar};
use common::values::params;

const SYNTAX: &str = "SyntaxError";

#[test]
fn statically_invalid_literal_arguments_are_syntax_errors() {
    let mut conn = connection();
    for (query, family) in [
        (
            "RETURN vector.similarity.cosine([true, false], [1, 0]) AS r",
            "vector similarity",
        ),
        ("RETURN vector([1, 2, 3], 3, STRING) AS r", "vector type"),
        (
            "RETURN vector([1, 2, 3], 0, INTEGER) AS r",
            "vector dimension",
        ),
        (
            "RETURN vector(\"1, 2, 3\", 3, INTEGER) AS r",
            "vector string form",
        ),
        ("RETURN vector([1, 2, 3]) AS r", "vector arity"),
        ("RETURN char_length([1, 2, 3])", "char_length"),
        ("RETURN NULLIF(1) AS x", "nullif arity"),
        (
            "RETURN format(date('2024-06-27'), 'yyyy', 'extra') AS x",
            "format arity",
        ),
        (
            "RETURN replace('woof', 'woof', 'meow', -1) AS r",
            "replace limit",
        ),
        ("RETURN date('2020-01-01', 42) AS x", "temporal pattern"),
        (
            "RETURN any(x IN 5 WHERE x > 0) AS result",
            "quantifier list",
        ),
        (
            "RETURN allReduce(acc = 0, x IN 5 | acc + x, acc < 5) AS result",
            "allReduce list",
        ),
        (
            "RETURN allReduce(acc = 0, x IN [1, 2, 3] | acc + x, acc) AS result",
            "allReduce predicate",
        ),
        (
            "RETURN reduce(a = 1, b in [date()] | a + b) AS r",
            "reduce temporal accumulator",
        ),
        (
            "MATCH (p) LIMIT -1 RETURN p.name",
            "standalone page statement",
        ),
        (
            "CALL { CREATE (n) } IN null CONCURRENT TRANSACTIONS",
            "in-transactions concurrency",
        ),
        (
            "RETURN [(a)-->(b) WHERE 123 | a] AS result",
            "static predicate",
        ),
    ] {
        assert_eq!(
            error_class_literal(&mut conn, query),
            SYNTAX,
            "{family}: `{query}`"
        );
    }
}

#[test]
fn static_statement_shape_rejections_are_syntax_errors() {
    let mut conn = connection();
    for (query, family) in [
        ("", "empty query"),
        ("\n", "newline-only query"),
        (
            "USE neo4j CALL { USE foo RETURN 1 AS x } RETURN x",
            "multiple graphs",
        ),
        (
            "MATCH p = ANY 0 (a)-[r]->(b) RETURN p",
            "path selector count",
        ),
    ] {
        assert_eq!(
            error_class_literal(&mut conn, query),
            SYNTAX,
            "{family}: `{query}`"
        );
    }
}

/// A literal temporal construction failure takes the *construction error's*
/// class: a text that cannot be parsed is the compile-time SyntaxError, while
/// an out-of-range zone offset is live Neo4j's ArgumentError. A bracketed
/// `GMT`/`UTC` zone carrying an offset tail names no zone region and rejects
/// as the SyntaxError class, whether the failure is the region parse's
/// unparsed remainder or the literal's whole-text match; a bracketed numeric
/// offset (`[+02:00]`, `[+02]`) names none either.
///
/// The rejection is a plan-time rule, so `EXPLAIN` raises it too. That is
/// deliberate (ADR-0566 item 5): a reference-engine probe accepts these under
/// `EXPLAIN` and raises a data exception only at execution, and the engine
/// keeps the earlier, statement-text rejection on every route.
#[test]
fn literal_temporal_failures_keep_their_class() {
    let mut conn = connection();
    for (query, class) in [
        ("RETURN date('2022-1') AS x", SYNTAX),
        ("RETURN date('not a date') AS x", SYNTAX),
        ("RETURN datetime('foo') AS x", SYNTAX),
        ("RETURN datetime('2024-02-29T10:15[GMT+2]') AS x", SYNTAX),
        (
            "RETURN datetime('2024-02-29T10:15[UTC+02:00]') AS x",
            SYNTAX,
        ),
        ("RETURN datetime('2024-02-29T10:15[+02:00]') AS x", SYNTAX),
        ("RETURN datetime('2024-02-29T10:15[+02]') AS x", SYNTAX),
        ("RETURN time('10:15[+02:00]') AS x", SYNTAX),
        (
            "RETURN datetime('2018-04-01T12:45:45+45') AS x",
            "ArgumentError",
        ),
        (
            "WITH time('12:34:56[Europe/Stockholm]') AS t RETURN t",
            "ArgumentError",
        ),
        ("RETURN duration('P1.5Y1M') AS x", "ArgumentError"),
    ] {
        // Plan-time rows raise the same class on every route, `EXPLAIN`
        // included, so each row is judged both ways.
        for statement in [query.to_string(), format!("EXPLAIN {query}")] {
            assert_eq!(
                error_class_literal(&mut conn, &statement),
                class,
                "`{statement}`"
            );
        }
    }
}

/// The runtime backstop keeps the TypeError class for a value whose type is
/// only known per row — the split live Neo4j makes.
#[test]
fn row_time_type_faults_stay_type_errors() {
    let mut conn = connection();
    conn.query("CREATE (:T {p: [1]})").unwrap();
    assert_eq!(
        error_class_literal(&mut conn, "MATCH (n:T) RETURN char_length(n.p) AS x"),
        "TypeError"
    );
    assert_eq!(
        error_class_literal(
            &mut conn,
            "UNWIND [1] AS x RETURN allreduce(acc = 0, y IN x | acc + y, acc < 5) AS r"
        ),
        "TypeError"
    );
}

/// A temporal value on the right of `IN` is the compile-time type mismatch:
/// the temporal-returning builtin family's declared result domain is one
/// temporal value or null, never a list, so live Neo4j 2026.11 (Cypher 25)
/// rejects `1 IN date('2024-02-29')` during semantic analysis (`expected
/// List<T> but was Date`) instead of answering it per row. The same
/// analysis reports the literal non-list right operands (`1 IN 2`,
/// `1 IN 'abc'`) — one family, one class. The family's accessor half
/// (REL8-2761): the clock spellings, `duration.between` and its
/// siblings, the epoch and truncate spellings, reject with their
/// constructor siblings.
#[test]
fn temporal_and_literal_in_right_operands_are_syntax_errors() {
    let mut conn = connection();
    for (query, family) in [
        ("RETURN 1 IN date('2024-02-29') AS c", "date"),
        ("RETURN 1 IN duration('P1D') AS c", "duration"),
        (
            "RETURN date('2024-02-29') IN date('2024-02-29') AS c",
            "date rhs",
        ),
        ("RETURN 'a' IN localtime('10:15') AS c", "localtime"),
        ("RETURN 1 IN time('10:15') AS c", "time"),
        ("RETURN 1 IN datetime('2024-02-29T10:15') AS c", "datetime"),
        (
            "RETURN 1 IN localdatetime('2024-02-29T10:15') AS c",
            "localdatetime",
        ),
        // The result type is the constructor's, not the arguments': every
        // argument spelling and the parenthesised call reject the same way.
        (
            "RETURN 1 IN (date('2024-02-29')) AS c",
            "parenthesised call",
        ),
        ("RETURN 1 IN date(null) AS c", "null argument"),
        (
            "RETURN 1 IN date({timezone: 'UTC'}) AS c",
            "clock-map argument",
        ),
        // The accessor spellings (REL8-2761).
        ("RETURN 1 IN date.realtime() AS c", "date.realtime"),
        (
            "RETURN 1 IN datetime.fromepoch(0, 0) AS c",
            "datetime.fromepoch",
        ),
        (
            "RETURN 1 IN duration.between(date('2024-01-01'), date('2024-02-01')) AS c",
            "duration.between",
        ),
        (
            "RETURN 1 IN duration.inMonths(date('2024-01-01'), date('2024-02-01')) AS c",
            "duration.inMonths",
        ),
        ("RETURN 1 IN date.truncate('year') AS c", "date.truncate"),
        ("RETURN 1 IN 2 AS c", "integer literal"),
        ("RETURN 1 IN 'abc' AS c", "string literal"),
    ] {
        assert_eq!(
            error_class_literal(&mut conn, query),
            SYNTAX,
            "{family}: `{query}`"
        );
    }
}

/// Unary `-` reads a number: a temporal-returning builtin call is the
/// compile-time mismatch — live Neo4j 2026.11 (Cypher 25) reports
/// `Type mismatch: expected Float or Integer but was <Kind>` during
/// semantic analysis, every temporal kind alike (the rule rejects the
/// whole declared domain, like its `IN`/boolean siblings) — while a
/// temporal value that reaches the negation per row (through a variable
/// or a subscript) keeps the runtime TypeError class, the split the
/// boolean-operand and `IN` rows above pin. The family's pinned sentence
/// and its answer-preservation rows live in `unary_minus_duration.rs`.
#[test]
fn temporal_negation_is_a_syntax_error_and_its_row_shapes_stay_type_errors() {
    let mut conn = connection();
    for (query, class) in [
        ("RETURN -duration('P1D') AS c", SYNTAX),
        (
            "RETURN -duration.between(date('2024-01-01'), date('2024-02-01')) AS c",
            SYNTAX,
        ),
        ("RETURN -date('2024-01-01') AS c", SYNTAX),
        ("RETURN -datetime('2024-02-29T10:15') AS c", SYNTAX),
        ("WITH duration('P1D') AS d RETURN -d AS c", "TypeError"),
        ("RETURN -[duration('P1D')][0] AS c", "TypeError"),
    ] {
        assert_eq!(error_class_literal(&mut conn, query), class, "`{query}`");
    }
}

/// The rule's negative boundary: a list or null right operand — a list of
/// temporal elements included — stays an answer, not an error.
#[test]
fn list_and_null_in_right_operands_stay_answers() {
    let mut conn = connection();
    for (query, expected) in [
        ("RETURN 1 IN [1, 2] AS c", relate::Value::Bool(true)),
        ("RETURN 1 IN null AS c", relate::Value::Null),
        (
            "RETURN date('2024-01-01') IN [date('2024-01-01')] AS c",
            relate::Value::Bool(true),
        ),
        (
            "RETURN 1 IN [date('2024-01-01')] AS c",
            relate::Value::Bool(false),
        ),
    ] {
        assert_eq!(scalar(&mut conn, query), expected, "`{query}`");
    }
}

/// A temporal-returning builtin in a boolean-operator operand position is
/// the compile-time type mismatch — the boolean-operator half of the same
/// declared-result-domain fact the `IN` rows above read: one temporal
/// value or null is never a boolean, so live Neo4j 2026.11 (Cypher 25)
/// rejects `date('2024-02-29') OR true` during semantic analysis
/// (`expected Boolean but was Date`). Either operand order — the
/// absorbing-constant fold cannot swallow a compile-time mismatch — and
/// every boolean operator; the shapes that failed at runtime before the
/// rule existed (`OR false`, `AND true`, `NOT`, `XOR`) fail one phase
/// earlier now, under the compile-time class live reports for all of
/// them. The accessor spellings (REL8-2761) read the same class.
#[test]
fn temporal_boolean_operator_operands_are_syntax_errors() {
    let mut conn = connection();
    for (query, family) in [
        ("RETURN date('2024-02-29') OR true AS c", "date or-true"),
        ("RETURN true OR date('2024-02-29') AS c", "true-or date"),
        ("RETURN date('2024-02-29') OR false AS c", "date or-false"),
        ("RETURN false OR date('2024-02-29') AS c", "false-or date"),
        ("RETURN date('2024-02-29') AND true AS c", "and"),
        ("RETURN date('2024-02-29') XOR true AS c", "xor"),
        ("RETURN NOT date('2024-02-29') AS c", "not"),
        ("RETURN duration('P1D') OR true AS c", "duration"),
        ("RETURN (date('2024-02-29')) OR true AS c", "parenthesised"),
        ("RETURN date(null) OR true AS c", "null argument"),
        (
            "RETURN date({timezone: 'UTC'}) OR true AS c",
            "clock-map argument",
        ),
        // The accessor spellings (REL8-2761).
        ("RETURN date.realtime() OR true AS c", "date.realtime"),
        (
            "RETURN duration.between(date('2024-01-01'), date('2024-02-01')) OR true AS c",
            "duration.between",
        ),
        (
            "WITH 1 AS x WHERE true OR date('2024-01-01') RETURN x",
            "where operand",
        ),
        // The bare WHERE root: the same compile-time class its nested
        // forms get (the pre-fix engine's runtime TypeError moved here).
        ("MATCH (n) WHERE date('2024-01-01') RETURN n", "where root"),
        (
            "MATCH (n) WHERE date.realtime() RETURN n",
            "clock where root",
        ),
        (
            "WITH 1 AS x WHERE date('2024-01-01') RETURN x",
            "with where root",
        ),
        (
            "CREATE (n {flag: date('2024-01-01') OR true})",
            "write-clause map",
        ),
    ] {
        assert_eq!(
            error_class_literal(&mut conn, query),
            SYNTAX,
            "{family}: `{query}`"
        );
    }
}

/// The rule's variable-bound half: a temporal value that reaches a
/// boolean operator through a *variable* is statically known through its
/// binding, so it rejects during semantic analysis like the direct call
/// — live 2026.10.2 (probed 2026-12-04) answers `UNWIND [date(…)] AS d
/// RETURN d OR false` with the compile-time `Type mismatch: expected
/// Boolean but was Date`; the pre-scope-pass engine answered it at
/// runtime only.
#[test]
fn variable_bound_temporal_boolean_operands_reject_at_compile_time_too() {
    let mut conn = connection();
    assert_eq!(
        error_class_literal(
            &mut conn,
            "UNWIND [date('2024-01-01')] AS d RETURN d OR false AS c"
        ),
        SYNTAX,
        "the operand is statically known through its binding"
    );
    let error = conn
        .query("UNWIND [date('2024-01-01')] AS d RETURN d OR false AS c")
        .unwrap_err()
        .to_string();
    assert!(error.contains("expected Boolean but was Date"), "{error}");
}

/// A statically-known STRING operand under a range subscript is the
/// compile-time list requirement: live Neo4j 2026.11 (Cypher 25) rejects
/// `'abc'[1..]` during semantic analysis (`Type mismatch: expected List<T>
/// but was String`), where Relate's runtime evaluator answered the
/// substring. The single-index form keeps its runtime rejection — one
/// detail, two phases.
#[test]
fn string_range_subscript_operands_are_syntax_errors() {
    let mut conn = connection();
    // One execution per row, both facets — the class the statement reports
    // and the text it ends with: the shared detail under its kind token,
    // composed from the one home, never a re-spelled copy. The
    // single-index row rides the same table — one detail, two phases.
    let subscript = format!(
        "{}: {}",
        relate_core::ErrorKind::InvalidArgumentType.as_str(),
        relate_core::SUBSCRIPT_LIST_OR_MAP_DETAIL
    );
    for (query, class) in [
        ("RETURN 'abc'[1..] AS c", SYNTAX),
        ("RETURN 'abc'[1..2] AS c", SYNTAX),
        ("RETURN 'abc'[..1] AS c", SYNTAX),
        ("RETURN ('a' + 'bc')[1..] AS c", SYNTAX),
        ("RETURN coalesce('abc'[1..], 'x') AS c", SYNTAX),
        ("EXPLAIN RETURN 'abc'[1..] AS c", SYNTAX),
        ("RETURN 'abc'[1] AS c", "TypeError"),
    ] {
        assert_ce_rejection(&mut conn, query, &subscript, class);
    }
}

/// The string rule's negative boundary: the operands it must leave
/// answering — lists and null keep their slice answers, a row-decided
/// STRING keeps today's substring (its type is only known per row; the
/// single-index form's runtime rejection rides the rejection table above).
#[test]
fn list_null_and_row_decided_range_subscripts_stay_answers() {
    let mut conn = connection();
    for (query, expected) in [
        ("RETURN [1, 2, 3][1..] AS c", common::values::ints(&[2, 3])),
        ("RETURN [1, 2, 3][..1] AS c", common::values::ints(&[1])),
        ("RETURN null[1..] AS c", relate::Value::Null),
        (
            "WITH head(['hello', 'x']) AS s RETURN s[1..] AS c",
            relate::Value::String("ello".into()),
        ),
    ] {
        assert_eq!(scalar(&mut conn, query), expected, "`{query}`");
    }
}

/// A list comprehension in a boolean position is the reference server's
/// own compile-time coercion refusal (live Neo4j 2026.11, Cypher 25:
/// "Coercion of list to boolean is not allowed. Please use
/// `NOT isEmpty(...)` instead.") — one class row per boolean position
/// the front end's policy covers, the code and GQLSTATUS pinned once on
/// the finding's shape. The sentence pins live with the position
/// coverage (`predicate_list_coercion.rs`, `boolean_operand_types.rs`).
#[test]
fn list_comprehension_boolean_positions_are_syntax_errors() {
    let mut conn = connection();
    for (query, family) in [
        (
            "MATCH (n:Person) WHERE [x IN n.tags | 1] RETURN n.name",
            "where root",
        ),
        ("RETURN NOT [x IN [1, 2] | x] AS c", "not operand"),
        (
            "RETURN [x IN [1, 2] | x] OR true AS c",
            "absorbing or operand",
        ),
        (
            "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, [y IN [1] | y]) AS r",
            "allReduce predicate",
        ),
    ] {
        assert_eq!(
            error_class_literal(&mut conn, query),
            SYNTAX,
            "{family}: `{query}`"
        );
    }
    let error = refused_literal(
        &mut conn,
        "MATCH (n:Person) WHERE [x IN n.tags | 1] RETURN n.name",
    );
    let info = relate::error_info(&error);
    assert_eq!(
        info.neo4j_code, "Neo.ClientError.Statement.SyntaxError",
        "{error}"
    );
    assert_eq!(info.gql_status, "42N06", "{error}");
}

/// A write aimed at a variable whose kind is statically known to be wrong is
/// the compile-time `SyntaxError` (live Neo4j 2026.11.0, `Type mismatch:
/// expected Node or Relationship but was <kind>` for a `SET v = <map>` /
/// `SET v += <map>` target, `v defined with conflicting type <kind>
/// (expected Node)` for a `CREATE`/`MERGE` pattern node that reuses a
/// non-node name) — whatever the row count, in an `ON CREATE` list and
/// under `EXPLAIN` too.
#[test]
fn write_targets_of_a_statically_wrong_kind_are_plan_time_syntax_errors() {
    const SET_TARGET: &str = "SET requires a node or relationship target";
    const REUSE: &str = "VariableTypeConflict";
    let mut conn = connection();
    for (body, sentence) in [
        ("WITH [1] AS a SET a = {}", SET_TARGET),
        ("WITH [1] AS a SET a += {}", SET_TARGET),
        ("WITH {x: 1} AS a SET a = {}", SET_TARGET),
        ("WITH 1 AS a SET a += {x: 1}", SET_TARGET),
        ("MATCH p = ()-->() SET p = {}", SET_TARGET),
        ("WITH 1 AS v MERGE (n:L) ON CREATE SET v = {}", SET_TARGET),
        ("UNWIND [] AS x WITH [1] AS a SET a = {}", SET_TARGET),
        ("WITH 'a' AS v CREATE (v)-[:T]->(:L)", REUSE),
        ("WITH 1 AS v MERGE (v)-[:T]->(:L)", REUSE),
        ("WITH {x: 1} AS m MERGE (m)-[:T]->(:L)", REUSE),
        ("MATCH ()-[r:T]->() CREATE (r)-[:T]->(:L)", REUSE),
        ("CREATE (a)-[r:T]->(b) CREATE (r)-[:T]->(a)", REUSE),
        ("WITH 1 AS p MATCH (n) CREATE (n)-[:T]->(p)", REUSE),
    ] {
        for statement in [body.to_string(), format!("EXPLAIN {body}")] {
            assert_compile_time_rejected(&mut conn, &statement, params(&[]), sentence);
        }
    }
}

/// The negative boundary of the write-target gates, every shape live Neo4j
/// 2026.11.0 admits under `EXPLAIN`: a node or relationship target, a null
/// or runtime-decided value (a parameter, a mixed or entity-valued UNWIND
/// source), a node alias reused beside a relationship, and the ordinary
/// patterns. (The reference also refuses a FOREACH loop variable and a
/// property-sourced UNWIND element, and an UNWIND over a uniform literal
/// list; the engine decides those per row.)
#[test]
fn write_targets_the_reference_admits_stay_answers() {
    let mut conn = connection();
    for body in [
        "MATCH (n) SET n = {a: 1}",
        "MATCH (n) SET n += {a: 1}",
        "MATCH ()-[r:T]->() SET r = {a: 1}",
        "WITH null AS a SET a = {}",
        "MATCH (n) WITH collect(n) AS ns UNWIND ns AS v SET v = {a: 1}",
        "MATCH (n) WITH n AS a, 1 AS k CREATE (a)-[:T]->(:L)",
        "CREATE (a)-[:T]->(a)",
        "CREATE (a:L)-[:T]->(b) CREATE (a)-[:U]->(b)",
        "MERGE (a:L)-[:T]->(b:L) ON CREATE SET a = {x: 1}",
        "OPTIONAL MATCH (n) WITH n SET n = {}",
    ] {
        // Admission is both phases: the statement answers, and it plans.
        run(&mut conn, body);
        run(&mut conn, &format!("EXPLAIN {body}"));
    }
    // These plan (live admits them under EXPLAIN); the write itself fails
    // per row with the node-type error, in both engines. A parameter has no
    // bound value here, so it only plans.
    for body in [
        "WITH null AS v CREATE (v)-[:T]->(:L)",
        "UNWIND [1, 'a'] AS v CREATE (v)-[:T]->(:L)",
        "WITH $p AS a SET a = {}",
    ] {
        run(&mut conn, &format!("EXPLAIN {body}"));
    }
}

/// An operator operand whose kind a variable or a caller parameter decides
/// is judged against the operator's signature during semantic analysis, as a
/// literal spelling already is (live Neo4j 2026.11.0): an `IN` right
/// operand that is not a list, a `=~` operand that is not a string, and a
/// subscript over a base or with an index of the wrong kind — whatever the
/// row count and under `EXPLAIN` too. A literal spelling keeps its own
/// rules (`'abc'[1]` stays a per-row error).
#[test]
fn operator_operands_of_a_statically_wrong_kind_are_plan_time_syntax_errors() {
    const LIST: &str = "expected List<T> but was";
    let mut conn = connection();
    for (body, sentence) in [
        ("WITH true AS a RETURN 0 IN a", format!("{LIST} Boolean")),
        ("WITH 'abc' AS s RETURN 1 IN s", format!("{LIST} String")),
        ("WITH {a: 1} AS m RETURN 1 IN m", format!("{LIST} Map")),
        (
            "MATCH (n)-[:T]->(m) WHERE n IN m RETURN n",
            format!("{LIST} Node"),
        ),
        ("MATCH p = ()-->() RETURN 1 IN p", format!("{LIST} Path")),
        ("UNWIND [1] AS x RETURN 0 IN x", format!("{LIST} Integer")),
        (
            "WITH 1 AS a RETURN 'a' =~ a",
            type_mismatch("String", "Integer"),
        ),
        (
            "WITH 1 AS a RETURN a =~ 'a'",
            type_mismatch("String", "Integer"),
        ),
        (
            "UNWIND [1] AS x UNWIND [2] AS y RETURN x =~ y",
            type_mismatch("String", "Integer"),
        ),
        ("WITH 1 AS a RETURN a[0]", format!("{LIST} Integer")),
        ("WITH 1 AS a RETURN a[0..1]", format!("{LIST} Integer")),
        ("WITH 'abc' AS s RETURN s[0]", format!("{LIST} String")),
        (
            "WITH 1 AS a RETURN a['x']",
            type_mismatch("Map, Node or Relationship", "Integer"),
        ),
        (
            "MATCH p = ()-->() RETURN p['x']",
            type_mismatch("Map, Node or Relationship", "Path"),
        ),
        ("MATCH p = ()-->() RETURN p[0]", format!("{LIST} Path")),
        ("MATCH (n) RETURN n[0..1]", format!("{LIST} Node")),
        ("WITH {a: 1} AS m RETURN m[0..1]", format!("{LIST} Map")),
        (
            "WITH [1] AS l RETURN l['x']",
            "list index must be given as Integer, but was String".to_string(),
        ),
        (
            "WITH [1] AS l RETURN l[true]",
            "list index must be given as Integer, but was Boolean".to_string(),
        ),
        (
            "WITH {a: 1} AS m RETURN m[0]",
            "map key must be given as String, but was Integer".to_string(),
        ),
        (
            "MATCH (n) RETURN n[0]",
            "node or relationship property key must be given as String, but was Integer"
                .to_string(),
        ),
        (
            "WITH [1] AS l RETURN l['a'..1]",
            type_mismatch("Integer", "String"),
        ),
        // The decision never needs a row.
        (
            "UNWIND [] AS x WITH true AS a RETURN 0 IN a",
            format!("{LIST} Boolean"),
        ),
        (
            "WITH 1 AS a RETURN CASE WHEN false THEN a[0] END",
            format!("{LIST} Integer"),
        ),
    ] {
        for statement in [body.to_string(), format!("EXPLAIN {body}")] {
            assert_compile_time_rejected(&mut conn, &statement, params(&[]), &sentence);
        }
    }
    // A bound parameter names itself.
    for (statement, value, sentence) in [
        (
            "RETURN 0 IN $p",
            relate::Value::Int(1),
            param_type_mismatch("p", "List<T>", "Integer"),
        ),
        (
            "RETURN 'a' =~ $p",
            relate::Value::Int(1),
            param_type_mismatch("p", "String", "Integer"),
        ),
        (
            "RETURN $p[0]",
            relate::Value::Int(1),
            param_type_mismatch("p", "List<T>", "Integer"),
        ),
    ] {
        assert_compile_time_rejected(&mut conn, statement, params(&[("p", value)]), &sentence);
    }
}

/// Live Neo4j 2026.11.0 types no Float-valued parameter statically: `x IN $p`
/// with `$p = 7.6` is a one-element membership test, and a Float parameter as
/// a subscript base, index or `=~` operand fails per row (a runtime error),
/// while a Float variable and every other scalar parameter stay the
/// compile-time type mismatch.
#[test]
fn a_float_parameter_is_the_runtimes_to_judge() {
    let mut conn = connection();
    for statement in [
        "RETURN $p[0]",
        "RETURN [1][$p]",
        "RETURN 'a' =~ $p",
        "WITH $p AS l RETURN l[0]",
        "WITH $p AS i RETURN [1][i]",
    ] {
        let error = common::rows::refused(
            &mut conn,
            statement,
            params(&[("p", relate::Value::Float(4.7))]),
        );
        common::rows::assert_error_class(&error, "TypeError", statement);
    }
    let result = conn
        .query_with_params(
            "UNWIND [7.6, 8.0] AS r WITH r WHERE r IN $p RETURN r",
            params(&[("p", relate::Value::Float(7.6))]),
        )
        .unwrap();
    assert_eq!(
        common::rows::first_column(&result),
        vec![relate::Value::Float(7.6)]
    );
    assert_compile_time_rejected(
        &mut conn,
        "WITH 7.6 AS f RETURN 7.6 IN f",
        params(&[]),
        "expected List<T> but was Float",
    );
}

/// The negative boundary, every shape live Neo4j 2026.11.0 admits under
/// `EXPLAIN`: a list, null and runtime-decided operand (a property read, a
/// mixed UNWIND source, an unbound parameter), the string predicates over
/// any operand (`ENDS WITH` answers null), the admitted index and key
/// kinds, a null base or index, and a literal spelling the engine decides
/// per row.
#[test]
fn operator_operands_the_reference_admits_stay_answers() {
    let mut conn = connection();
    for body in [
        "WITH [1] AS a RETURN 1 IN a",
        "WITH null AS a RETURN 1 IN a",
        "WITH 'x' AS a RETURN a =~ 'x'",
        "WITH 1 AS a RETURN a ENDS WITH 'x', a STARTS WITH 'x', a CONTAINS 'x'",
        "UNWIND [1, 'a'] AS x RETURN x =~ 'a'",
        "UNWIND [[1, 2], [3]] AS l RETURN l[0], l[0..1], l[null], l[-1]",
        "WITH [1, 2] AS l RETURN l[0], l[0..1], l[..1], l[1..], l[null..1]",
        "WITH {a: 1} AS m RETURN m['a'], m[null]",
        "MATCH (n) RETURN n['x'], n[null]",
        "MATCH ()-[r]->() RETURN r['x']",
        "WITH null AS b RETURN b[0], b['x'], b[0..1]",
        "MATCH (n) RETURN n.q[0], n.q ENDS WITH 'a', 0 IN n.q, n.q =~ 'a'",
        "WITH 1 AS a RETURN 1 IN [a]",
        "MATCH (n) WITH collect(n) AS ns RETURN ns[0], ns[0..1], 1 IN ns",
    ] {
        // Admission is both phases: the statement answers, and it plans.
        run(&mut conn, body);
        run(&mut conn, &format!("EXPLAIN {body}"));
    }
    // Literal spellings keep their own per-row rules.
    for body in ["RETURN 'abc'[1]", "RETURN [1]['x']", "RETURN 1[0]"] {
        run(&mut conn, &format!("EXPLAIN {body}"));
    }
    // A parameter has no bound value here: the statement only plans.
    for body in ["RETURN 1 IN $p", "RETURN $p[0]", "RETURN 'a' =~ $p"] {
        run(&mut conn, &format!("EXPLAIN {body}"));
    }
}
