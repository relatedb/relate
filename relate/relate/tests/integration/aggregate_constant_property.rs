//! An aggregate combined with a constant that has a property access —
//! a map literal's property (`count(*) * {a: 1}.a`), a temporal
//! constructor's component (`count(*) * date('2024-01-01').year`), a
//! point constructor's coordinate (`count(*) *
//! point({x: 1.0, y: 2.0}).x`), and arithmetic over one
//! (`count(*) * ({a: 1}.a + 1)`) — is accepted with the constant's
//! value, found by differential testing against the reference engine:
//! the grouping walk's atomic-leaf classification descends into a
//! property whose target mentions no scope input (no row variable, no
//! client parameter — both halves answered with the same deep reach,
//! so a parameter nested under a subquery body or a pattern's property
//! map reads as an input like a bare one), exactly as it already
//! descended through the call and indexing shapes (`count(*) *
//! size('abc')`, `count(*) * [1, 2][0]`). The executed answers (the
//! reference engine's) are pinned here, beside the counter-cases the
//! widening must not cross: a real variable's property, a
//! constant-carrying map that reads a variable, and a parameter
//! property (`$p.x` — a parameter's value arrives from outside the
//! statement, so it stays under the grouping discipline). Volatile
//! call sites are no grouping input either — the reference's gate
//! admits `count(*) * rand()` and the property on one (the latter
//! answering the evaluator's type error) — and the no-input spellings
//! beyond the reported four (arithmetic inside the container, a
//! chained component of a constant) answer the reference's values;
//! both ride the same descent and are pinned with it.

use crate::common;

use std::collections::BTreeMap;

use relate::{Connection, Value};

use common::{connection, err_text, string};

/// Run `query` and assert it answers exactly one row of `expected` —
/// the query-and-assert shape every accept case in this family pins.
fn answers_one_row(c: &mut Connection, query: &str, expected: Value) {
    let r = c.query(query).unwrap();
    assert_eq!(r.rows, vec![vec![expected]], "{query}");
}

// The four reported shapes, executed with their answers: over the
// degenerate single-row group each count is 1, so the constant's own
// value answers.
#[test]
fn an_aggregate_over_a_constant_with_a_property_access_answers_the_constant() {
    let mut c = connection();
    for (query, expected) in [
        ("RETURN count(*) * {a: 1}.a AS c", Value::Int(1)),
        (
            "RETURN count(*) * date('2024-01-01').year AS c",
            Value::Int(2024),
        ),
        (
            "RETURN count(*) * point({x: 1.0, y: 2.0}).x AS c",
            Value::Float(1.0),
        ),
        ("RETURN count(*) * ({a: 1}.a + 1) AS c", Value::Int(2)),
    ] {
        answers_one_row(&mut c, query, expected);
    }
}

// The same shapes over real rows and through a WITH projection: the
// aggregate folds the group (count 3) and the spelled constant
// multiplies per group — the grouping discipline is the only thing
// that changed, not the arithmetic.
#[test]
fn the_constant_property_rides_real_groups_and_with_projections() {
    let mut c = connection();
    answers_one_row(
        &mut c,
        "UNWIND [1, 2, 3] AS x RETURN count(*) * {a: 5}.a AS c",
        Value::Int(15),
    );
    answers_one_row(
        &mut c,
        "UNWIND [1, 2] AS x WITH count(*) * {a: 2}.a AS c RETURN c",
        Value::Int(4),
    );
    // A constructor over a spelled constant target nests the same way:
    // the temporal component of a constructed map's date.
    answers_one_row(
        &mut c,
        "UNWIND [1] AS x RETURN count(*) * date({a: '2024-01-01'}.a).year AS c",
        Value::Int(2024),
    );
}

// The controls the walk already descended through — a call and an
// indexing of constants — keep their answers, pinning that the fix
// widened the property arm only.
#[test]
fn the_call_and_indexing_controls_keep_their_answers() {
    let mut c = connection();
    for (query, expected) in [
        ("RETURN count(*) * [1, 2][0] AS c", Value::Int(1)),
        ("RETURN count(*) * size('abc') AS c", Value::Int(3)),
        ("RETURN count(*) * abs(-1) AS c", Value::Int(1)),
    ] {
        answers_one_row(&mut c, query, expected);
    }
}

// The widening stops at the row: a real variable's property beside an
// aggregate stays the ambiguous-aggregation rejection, and a
// constant-carrying container that reads a variable surfaces that
// read — the property of `{a: x}` is a row read, not a constant.
#[test]
fn row_reading_targets_stay_rejected() {
    let mut c = connection();
    c.query("CREATE (:N {prop: 1})").unwrap();

    let err = err_text(c.query("MATCH (n) RETURN count(*) * n.prop AS c"));
    assert!(
        err.contains("AmbiguousAggregationExpression"),
        "a real variable's property must stay rejected, got: {err}"
    );

    let err = err_text(c.query("UNWIND [1] AS x RETURN count(*) * {a: x}.a AS c"));
    assert!(
        err.contains("AmbiguousAggregationExpression"),
        "a variable-carrying map's property must stay rejected, got: {err}"
    );
}

// A parameter's property stays under the grouping discipline — the
// parameter's value arrives from the client, outside the statement —
// both as the bare base and as a constructor's argument.
#[test]
fn parameter_properties_stay_rejected() {
    let mut c = connection();
    let params = BTreeMap::from([(
        "p".to_string(),
        Value::Map(BTreeMap::from([("x".to_string(), Value::Int(2))]).into()),
    )]);
    let err = err_text(c.query_with_params("RETURN count(*) * $p.x AS c", params.clone()));
    assert!(
        err.contains("must be a grouping key"),
        "a parameter property must stay a grouping-key question, got: {err}"
    );
    let err = err_text(c.query_with_params("RETURN count(*) * date($p.x).year AS c", params));
    assert!(
        err.contains("must be a grouping key"),
        "a constructor of a parameter must stay a grouping-key question, got: {err}"
    );
}

// The parameter probe's deep reach, end to end: a parameter nested
// under a subquery body or a pattern's property map — where the
// shallow child walk cannot see it — reads as a scope input like a
// bare one, so the property on such a target stays under the grouping
// discipline. The no-parameter twins descend and answer the
// evaluator, exactly as before.
#[test]
fn a_parameter_nested_under_a_subquery_or_pattern_reads_as_an_input() {
    let mut c = connection();
    let params = BTreeMap::from([("k".to_string(), Value::Int(1))]);
    for query in [
        "RETURN count(*) * (COUNT { RETURN $k }).x AS c",
        "RETURN count(*) * exists { MATCH ( {p: $k}) }.x AS c",
    ] {
        let err = err_text(c.query_with_params(query, params.clone()));
        assert!(
            err.contains("must be a grouping key"),
            "{query}: the nested parameter must read as an input, got: {err}"
        );
    }
    // The no-parameter twins carry no input: the gate admits them and
    // the evaluator answers the property-on-scalar type error.
    for query in [
        "RETURN count(*) * (COUNT { RETURN 1 }).x AS c",
        "RETURN count(*) * exists { MATCH ( {p: 1}) }.x AS c",
    ] {
        let err = err_text(c.query(query));
        assert!(
            err.contains("property access requires a map"),
            "{query}: the no-parameter twin must reach the evaluator, got: {err}"
        );
    }
}

// The no-input statement's wider spellings and the volatile boundary,
// every answer the live reference's (Neo4j 2026.10.1 enterprise,
// probed 2026-12-03): arithmetic inside the container and a chained
// component of a constant answer the reference's values through the
// same descent, and a volatile call site is no grouping input — the
// reference's gate admits the bare call beside an aggregate and the
// property on one, the latter answering the evaluator's
// property-on-float type error, not a grouping rejection.
#[test]
fn the_no_input_spellings_and_volatile_calls_match_the_reference() {
    let mut c = connection();
    answers_one_row(&mut c, "RETURN count(*) * {a: 1 + 2}.a AS c", Value::Int(3));
    answers_one_row(
        &mut c,
        "RETURN count(*) * {a: {b: 2}}.a.b AS c",
        Value::Int(2),
    );

    // The volatile call sites: admitted beside the aggregate, answering
    // the evaluator (the reference's own verdicts).
    answers_one_row(
        &mut c,
        "RETURN valueType(count(*) * rand()) AS c",
        string("FLOAT NOT NULL"),
    );

    // A property on one passes the gate and answers the evaluator's
    // property-on-float rejection — the reference's own verdict shape.
    let err = err_text(c.query("RETURN count(*) * rand().x AS c"));
    assert!(err.contains("property access requires a map"), "got: {err}");
}
