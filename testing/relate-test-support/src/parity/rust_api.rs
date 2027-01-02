//! The Rust API as a surface of the string-hardening run (ADR-1054): the one
//! place a string case is run against the embedded API, shared by the Rust
//! runner and by every other surface's runner, which needs the Rust answer
//! as the baseline it compares with.

use super::outcome::{Failure, Outcome, Rows};
use super::strings::{Answer, StringCase};
use super::strings_judge::SurfaceAnswers;
use super::val::Val;
use relate::{Database, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The Rust API's value in the normalized form. A value class not
/// normalized is a refusal that names it, never a guess.
pub fn rust_value(value: &Value) -> Result<Val, String> {
    Ok(match value {
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Bool(*b),
        Value::Int(i) => Val::Int(*i),
        Value::Float(f) => Val::float(*f),
        Value::String(s) => Val::Str(s.to_string()),
        Value::List(items) => Val::List(items.iter().map(rust_value).collect::<Result<_, _>>()?),
        Value::Map(map) => Val::Map(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), rust_value(v)?)))
                .collect::<Result<BTreeMap<_, _>, String>>()?,
        ),
        other => {
            return Err(format!(
                "value class not normalized in this slice: {other:?}"
            ))
        }
    })
}

/// One case on a fresh in-memory store: the setup, then the statement with
/// the text as `$s`.
pub fn rust_answer(case: &StringCase, text: &str) -> Answer {
    let db = Database::open(":memory:").expect("open");
    let mut conn = db.connect().expect("connect");
    for statement in case.setup_text() {
        conn.query(&statement)
            .unwrap_or_else(|e| panic!("{}: setup `{statement}`: {e}", case.id));
    }
    let params = BTreeMap::from([("s".to_string(), Value::String(Arc::from(text)))]);
    match conn.query_with_params(&case.statement_text(), params) {
        Ok(result) => Answer {
            outcome: Outcome::Rows(Rows {
                columns: result.header.columns.clone(),
                rows: result
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|v| rust_value(v).unwrap_or_else(|e| panic!("{}: {e}", case.id)))
                            .collect()
                    })
                    .collect(),
                query_type: Some(result.header.query_type.as_str().to_string()),
                namespace: Some(result.header.namespace.as_str().to_string()),
                counters: None,
                notifications: None,
            }),
            message: None,
        },
        Err(e) => {
            let info = relate::error_info(&e);
            Answer {
                outcome: Outcome::Failed(Failure {
                    gql_status: Some(info.gql_status.to_string()),
                    neo4j_code: Some(info.neo4j_code.to_string()),
                }),
                message: Some(e.to_string()),
            }
        }
    }
}

/// The Rust API's answer to every case it can run, in case order. A case
/// whose input only a wire surface can carry has no answer here.
pub fn rust_answers(cases: &[StringCase]) -> SurfaceAnswers {
    cases
        .iter()
        .filter_map(|case| {
            let text = case.text()?;
            Some((case.id.clone(), rust_answer(case, text)))
        })
        .collect()
}
