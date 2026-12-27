//! The Rust-API runner of the cross-surface parity gate (ADR-1054): runs
//! every scenario of `testing/relate-test-support/parity/scenarios.json`
//! against the embedded API, checks the committed reference against what it
//! answers, and is the only place the reference is ever regenerated from.
//! Every other surface compares its own answers with that file.

use relate::{Database, Value};
use relate_test_support::parity::{
    check_reference, counters_from_wire, load_scenarios, Counters, Failure, Outcome, Rows,
    Scenario, Val,
};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The Rust API's value in the normalized form. A value class the first
/// slice does not normalize is a refusal that names it, never a guess:
/// the scenario must say it is deferred instead.
fn normalize(value: &Value) -> Result<Val, String> {
    Ok(match value {
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Bool(*b),
        Value::Int(i) => Val::Int(*i),
        Value::Float(f) => Val::float(*f),
        Value::String(s) => Val::Str(s.to_string()),
        Value::List(items) => Val::List(items.iter().map(normalize).collect::<Result<_, _>>()?),
        Value::Map(map) => Val::Map(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), normalize(v)?)))
                .collect::<Result<BTreeMap<_, _>, String>>()?,
        ),
        other => {
            return Err(format!(
                "value class not normalized in this slice: {other:?}"
            ))
        }
    })
}

/// The 11 counters as the wire states them (ADR-1056): the engine's own wire
/// encoder renders the snapshot and the gate's strict reader reads it back, so
/// the counter names exist once, in the kit.
fn counters(stats: &relate::QueryStats) -> Counters {
    let wire = relate_model::wire::stats_to_wire_json(&relate::query_stats_to_wire(stats));
    counters_from_wire(&wire).expect("the engine's wire snapshot carries the 11 counters")
}

/// A scenario parameter (plain JSON) as the Rust API's value.
pub(crate) fn parameter(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => Value::Int(n.as_i64().expect("scenario parameters are integers")),
        Json::String(s) => Value::String(Arc::from(s.as_str())),
        Json::Array(items) => Value::List(Arc::new(items.iter().map(parameter).collect())),
        Json::Object(_) => panic!("scenario parameters have no map form"),
    }
}

fn run(scenario: &Scenario) -> Outcome {
    let db = Database::open(":memory:").expect("open");
    let mut conn = db.connect().expect("connect");
    for statement in &scenario.setup {
        conn.query(statement)
            .unwrap_or_else(|e| panic!("{}: setup `{statement}`: {e}", scenario.id));
    }
    let params = scenario
        .parameters
        .iter()
        .map(|(k, v)| (k.clone(), parameter(v)))
        .collect();
    match conn.query_with_params(&scenario.statement, params) {
        Ok(result) => Outcome::Rows(Rows {
            columns: result.header.columns.clone(),
            rows: result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|v| normalize(v).unwrap_or_else(|e| panic!("{}: {e}", scenario.id)))
                        .collect()
                })
                .collect(),
            query_type: Some(result.header.query_type.as_str().to_string()),
            namespace: Some(result.header.namespace.as_str().to_string()),
            counters: Some(counters(&result.stats)),
            notifications: Some(
                result
                    .notifications()
                    .iter()
                    .map(|n| n.code().to_string())
                    .collect(),
            ),
        }),
        Err(e) => {
            let info = relate::error_info(&e);
            Outcome::Failed(Failure {
                gql_status: Some(info.gql_status.to_string()),
                neo4j_code: Some(info.neo4j_code.to_string()),
            })
        }
    }
}

/// The Rust API's answer to every scenario, in scenario order.
pub(crate) fn live() -> Vec<(String, Outcome)> {
    load_scenarios()
        .iter()
        .map(|s| (s.id.clone(), run(s)))
        .collect()
}

#[test]
fn the_committed_reference_is_what_the_rust_api_answers() {
    if let Err(message) = check_reference(&live()) {
        panic!("{message}");
    }
}

#[test]
fn the_rust_api_answers_a_scenario_the_same_way_twice() {
    assert_eq!(
        live(),
        live(),
        "a scenario's answer must be deterministic for the gate to be one"
    );
}
