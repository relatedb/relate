//! The derived-type model's pins: every sentence the reference engine reports for
//! a boolean position's operand (probed live 2026.10.2), and the shapes the
//! model declines — the runtime's and other rules' to answer.
use super::super::static_types::{parse_and_check_static_ops, static_rejection};
use super::*;
use crate::ast::tree::tests::return_expr_of;

fn name_of(expr: &str) -> Option<String> {
    derived_type(&return_expr_of(&format!("RETURN {expr} AS v"))).map(|ty| ty.camel_name())
}

/// Each row's expected name is the reference engine's sentence type
/// (probed live 2026.10.2, `WHERE <expr>`).
#[test]
fn derived_types_name_the_reference_types() {
    for (expr, expected) in [
        ("size('a')", "Integer"),
        // An aggregating call's kind-decided return (probed 2026-12-05:
        // `RETURN <aggregate> OR true` names the kind's own type).
        ("count(*)", "Integer"),
        ("count(n)", "Integer"),
        ("sum(n.age)", "Float, Integer or Duration"),
        ("avg(n.age)", "Float, Integer or Duration"),
        ("percentileDisc(n.age, 0.5)", "Float or Integer"),
        ("percentileCont(n.age, 0.5)", "Float"),
        ("stDev(n.age)", "Float"),
        ("stDevP(n.age)", "Float"),
        ("collect(n)", "List"),
        ("count(*) + 1", "Integer"),
        ("head([count(*)])", "Integer"),
        ("coalesce(count(*), 1)", "Integer"),
        ("toInteger('Bob')", "Integer"),
        ("toFloat(1)", "Float"),
        ("toString(1)", "String"),
        ("point({x: 1, y: 1})", "Point"),
        ("(2.0 / 7) * toInteger('Bob')", "Float"),
        ("null * 2", "Float, Integer or Duration"),
        ("2 * null", "Float, Integer or Duration"),
        ("null * 2.0", "Float or Duration"),
        ("null / 2", "Float, Integer or Duration"),
        ("2 / null", "Float or Integer"),
        ("2.0 / null", "Float"),
        ("null - 2", "Float or Integer"),
        ("null - 2.0", "Float"),
        ("null % 2", "Float or Integer"),
        ("null ^ 2", "Float"),
        ("n.x * n.y", "Float, Integer or Duration"),
        ("n.x / n.y", "Float, Integer or Duration"),
        ("n.x % n.y", "Float or Integer"),
        ("$p * 2", "Float, Integer or Duration"),
        ("-n.x", "Float or Integer"),
        ("+n.x", "Float or Integer"),
        ("-size('a')", "Integer"),
        ("size('a') + 1", "Integer"),
        ("size('a') + 'x'", "String"),
        ("size('a') * 1.5", "Float"),
        ("1 + 1", "Integer"),
        ("1 / 2", "Integer"),
        ("2 ^ 2", "Float"),
        ("null * duration('P1D')", "Duration"),
        ("duration('P1D') / 2", "Duration"),
        ("size('a') * duration('P1D')", "Duration"),
        // The subtraction family over unknown operands — the
        // temporal rows the lattice carries (probed 2026.10.2).
        (
            "n.x - n.y",
            "Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
        ),
        (
            "n.x - duration('P1D')",
            "Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
        ),
        ("date() - n.y", "Date"),
        ("datetime() - n.y", "DateTime"),
        ("n.x - 1", "Float or Integer"),
        // The argument-decided returns.
        ("head([1])", "Integer"),
        ("last([1.0])", "Float"),
        ("head([true])", "Boolean"),
        ("head(labels(n))", "String"),
        ("coalesce(1, 2)", "Integer"),
        ("coalesce(date(), 2)", "Integer or Date"),
        ("coalesce('a', 1)", "Integer or String"),
        ("coalesce(date(), 'a')", "String or Date"),
        ("coalesce('a', duration('P1D'))", "String or Duration"),
        ("coalesce(1, 2, date())", "Integer or Date"),
        // A subscript over a uniformly typed list (ADR-0789): an index
        // reads the element whatever its value, a slice the list.
        ("[1][0]", "Integer"),
        ("['a'][9]", "String"),
        ("[[1]][0][0]", "Integer"),
        ("[1][0..1]", "List"),
        ("head([[1]])[0]", "Integer"),
    ] {
        assert_eq!(name_of(expr).as_deref(), Some(expected), "`{expr}`");
    }
}

/// The shapes the model declines: the reference accepts the first
/// group statically, and the rest are outside the model (another
/// rule's or the runtime's).
#[test]
fn undecided_shapes_decline() {
    for expr in [
        "n.name",
        "timestamp()",
        "null + 2",
        "n.x + 1",
        "null + 'a'",
        "x * 2",
        "n.x - date()",
        "size('a') - duration('P1D')",
        "-duration('P1D')",
        "nosuch() * 2",
        // The `min`/`max` aggregates stay undecided: the reference
        // answers them per row, never rejecting (probed 2026-12-05), so
        // the runtime keeps their answers.
        "min(n.age)",
        "max(n.age)",
        "min(n.age) * 2",
        // A call outside its kind's arity contract declines — the call's
        // own arity rejection is the reference's first answer (probed:
        // a short-handed and an over-armed `percentileDisc` both answer
        // `Insufficient/Too many parameters`, never the mismatch).
        "percentileDisc(n.age)",
        "percentileDisc(n.age, 0.5, 1)",
        // The argument-decided returns' undecided shapes. A null or
        // boolean argument answers a decided-but-admitted type
        // instead (the controls pin those); a heterogeneous list, an
        // undecided element or argument, and a kind outside the
        // lattice leave the return undecided.
        "head([1, 'a'])",
        "head(n.x)",
        "head([1], [2])",
        "coalesce(1, n.x)",
        "coalesce([1], 2)",
        // A subscript over a heterogeneous, element-undecided or map
        // base declines.
        "[1, 'a'][0]",
        "n.x[0]",
        "$p[0]",
        "{k: 1}['k']",
        "[n.x][0]",
    ] {
        assert_eq!(name_of(expr), None, "`{expr}`");
    }
}

/// The boolean positions read the rule: the predicate roots (`MATCH`,
/// `WITH`, `CALL … YIELD` `WHERE`) and the boolean operators'
/// operands, each rejecting at compile time with the reference
/// engine's sentence (its source position aside).
#[test]
fn boolean_positions_reject_a_derived_non_boolean_type() {
    for (query, kind) in [
        (
            "MATCH (n:Person {name: 'nobody'}) WHERE size(n.name) RETURN n",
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
        ("MATCH (n:Movie) WHERE 1 + 1 RETURN n", "Integer"),
        ("MATCH (n:Movie) WHERE -(1 + 1) RETURN n", "Integer"),
        ("MATCH (n:Movie) WHERE 'x' + 1 RETURN n", "String"),
        ("MATCH (n:Movie) WHERE e() RETURN n", "Float"),
        (
            "MATCH (n:Movie) WHERE point({x: 1, y: 1}) RETURN n",
            "Point",
        ),
        ("MATCH (n:Movie) WHERE n.x - 1 RETURN n", "Float or Integer"),
        ("WITH 1 AS x WHERE size('a') RETURN x", "Integer"),
        (
            "CALL db.labels() YIELD label WHERE size(label) RETURN label",
            "Integer",
        ),
        ("MATCH (n:Movie) WHERE NOT size('a') RETURN n", "Integer"),
        (
            "MATCH (n:Movie) WHERE true AND size('a') RETURN n",
            "Integer",
        ),
        (
            "MATCH (n:Movie) WHERE size('a') OR true RETURN n",
            "Integer",
        ),
        ("RETURN size('a') XOR false AS c", "Integer"),
        (
            "MATCH (n:Movie) WHERE true OR n.x * 2 RETURN n",
            "Float, Integer or Duration",
        ),
        (
            "RETURN null * 2 AND true AS c",
            "Float, Integer or Duration",
        ),
        // The subtraction family (probed 2026.10.2).
        (
            "MATCH (n:Movie) WHERE n.x - n.y RETURN n",
            "Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
        ),
        (
            "MATCH (n:Movie) WHERE n.x - duration('P1D') RETURN n",
            "Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
        ),
        ("MATCH (n:Movie) WHERE date() - n.y RETURN n", "Date"),
        // The argument-decided returns.
        ("MATCH (n:Movie) WHERE head([1]) RETURN n", "Integer"),
        ("MATCH (n:Movie) WHERE coalesce(1, 2) RETURN n", "Integer"),
        (
            "MATCH (n:Movie) WHERE coalesce(date(), 2) RETURN n",
            "Integer or Date",
        ),
    ] {
        let err = static_rejection(query, ErrorKind::InvalidArgumentType);
        assert_eq!(
            err.to_string(),
            format!("InvalidArgumentType: Type mismatch: expected Boolean but was {kind}"),
            "`{query}`"
        );
    }
}

/// The operand error the boolean position surfaces ahead of its own
/// mismatch sentence — the reference's own asymmetry: the left
/// against the operator's full signature, the right against the
/// left's resolved domain (all probed 2026.10.2).
#[test]
fn boolean_positions_surface_the_operand_error() {
    for (query, sentence) in [
        (
            "MATCH (n:Movie) WHERE 'a' * 2 RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was String",
        ),
        (
            "MATCH (n:Movie) WHERE true * 2 RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was Boolean",
        ),
        (
            "MATCH (n:Movie) WHERE null * date() RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was Date",
        ),
        (
            "MATCH (n:Movie) WHERE date() * 2 RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was Date",
        ),
        (
            "MATCH (n:Movie) WHERE 'a' - 2 RETURN n",
            "Type mismatch: expected Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime but was String",
        ),
        (
            "MATCH (n:Movie) WHERE [1] - 2 RETURN n",
            "Type mismatch: expected Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime but was List<Integer>",
        ),
        (
            "MATCH (n:Movie) WHERE date() - 2 RETURN n",
            "Type mismatch: expected Duration but was Integer",
        ),
        (
            "MATCH (n:Movie) WHERE date() - date() RETURN n",
            "Type mismatch: expected Duration but was Date",
        ),
        (
            "MATCH (n:Movie) WHERE n.x - date() RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was Date",
        ),
        (
            "MATCH (n:Movie) WHERE size('a') - duration('P1D') RETURN n",
            "Type mismatch: expected Float or Integer but was Duration",
        ),
        (
            "MATCH (n:Movie) WHERE 'a' / 2 RETURN n",
            "Type mismatch: expected Float, Integer or Duration but was String",
        ),
        (
            "MATCH (n:Movie) WHERE 2 / duration('P1D') RETURN n",
            "Type mismatch: expected Float or Integer but was Duration",
        ),
        (
            "MATCH (n:Movie) WHERE duration('P1D') / duration('P1D') RETURN n",
            "Type mismatch: expected Float or Integer but was Duration",
        ),
        (
            "MATCH (n:Movie) WHERE 'a' % 2 RETURN n",
            "Type mismatch: expected Float or Integer but was String",
        ),
        (
            "MATCH (n:Movie) WHERE 'a' ^ 2 RETURN n",
            "Type mismatch: expected Float but was String",
        ),
        (
            "MATCH (n:Movie) WHERE duration('P1D') ^ 2 RETURN n",
            "Type mismatch: expected Float but was Duration",
        ),
        (
            "MATCH (n:Movie) WHERE 2 ^ 'a' RETURN n",
            "Type mismatch: expected Float but was String",
        ),
    ] {
        let err = static_rejection(query, ErrorKind::InvalidArgumentType);
        assert_eq!(
            err.to_string(),
            format!("InvalidArgumentType: {sentence}"),
            "`{query}`"
        );
    }
}

/// The controls: genuinely boolean predicates, the shapes the
/// reference engine accepts statically, and a bare literal root,
/// which stays the planner's own rejection.
#[test]
fn boolean_and_undecided_predicates_keep_their_answers() {
    for query in [
        "MATCH (n:Movie) WHERE n.name IS NOT NULL RETURN n",
        "MATCH (n:Movie) WHERE true RETURN n",
        "MATCH (n:Movie) WHERE size(n.name) > 0 RETURN n",
        "MATCH (n:Movie) WHERE toInteger('1') = 1 RETURN n",
        "MATCH (n:Movie) WHERE size(n.name) IN [1] RETURN n",
        "MATCH (n:Movie) WHERE toBoolean('x') AND true RETURN n",
        "MATCH (n:Movie) WHERE n.name RETURN n",
        "MATCH (n:Movie) WHERE timestamp() RETURN n",
        "MATCH (n:Movie) WHERE null + 2 RETURN n",
        "MATCH (n:Movie) WHERE n.x + 1 RETURN n",
        "MATCH (n:Movie) WHERE null RETURN n",
        "MATCH (n:Movie) WHERE head([true]) RETURN n",
        "MATCH (n:Movie) WHERE coalesce(true, 1) RETURN n",
        "MATCH (n:Movie) WHERE coalesce(1, null) RETURN n",
        "MATCH (n:Movie) WHERE coalesce([1], 2) RETURN n",
        "MATCH (n:Person {name: 'nobody'}) WHERE reverse(1) IN ['x'] RETURN n",
        "MATCH (n:Movie) WHERE 1 RETURN n",
        "MATCH (n:Movie) WHERE -1 RETURN n",
        "RETURN size('a') AS c",
        "RETURN null * 2 AS c",
        // The operand error is a boolean position's to surface: in a
        // value position the runtime keeps the per-row answer.
        "RETURN 'a' * 2 AS c",
        "RETURN date() - 2 AS c",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

#[test]
fn boolean_types_are_admitted() {
    for expr in [
        "toBoolean('x')",
        "1 = 1",
        "NOT true",
        "null",
        "head([true])",
        "coalesce(true, 1)",
    ] {
        let ty = derived_type(&return_expr_of(&format!("RETURN {expr} AS v"))).expect("decided");
        assert!(ty.may_be_boolean(), "`{expr}`");
    }
}
