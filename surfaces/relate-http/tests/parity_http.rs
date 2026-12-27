//! The HTTP runner of the cross-surface parity gate (ADR-1054): every
//! scenario of the shared set goes through `POST /db/neo4j/query/v2` on a
//! loopback server and is compared with the committed reference.
//!
//! The normalizer applies only what `docs/api/http/spec.md` documents
//! under "Response envelope (success, 200)": plain-JSON values (a JSON
//! integer is an integer, a JSON number with a fraction or exponent is a
//! float, an object is a map, an array a list), rows aligned with
//! `data.fields`, and on failure `errors[0].code` as the GQLSTATUS. The
//! envelope carries no query type, no resolved namespace and no Neo4j status
//! code: those are contract gaps (result metadata stays aligned across
//! surfaces), recorded in `KNOWN_DIVERGENCES` with their ticket and red
//! the day the surface returns them. `non-finite floats` are the strings
//! the spec documents, which the plain form cannot tell from a string, so
//! that scenario is deferred here. Counters are asked for with
//! `includeCounters` (the spec: present "when `includeCounters` was true or
//! the statement updated the graph"), so one is never absent from the
//! comparison; see [`notifications`] for the one reading rule (ADR-1056).

#![forbid(unsafe_code)]

use std::net::TcpListener;
use std::sync::Arc;

use relate::Database;
use relate_auth::AuthConfig;
use relate_http::{serve, HttpConfig};
use relate_test_support::parity::{
    compare, counters_from_wire, judge, load_reference, load_scenarios, notification_codes,
    reference_for, Failure, Outcome, Rows, Scenario, Surface, Val,
};
use serde_json::Value as Json;

const SURFACE: Surface = Surface::Http;

fn start() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        serve(
            Arc::new(Database::open(":memory:").unwrap()),
            listener,
            HttpConfig::new(AuthConfig::None),
        )
        .expect("serve starts")
    });
    format!("http://127.0.0.1:{port}")
}

/// The plain-JSON value as the normalized value (spec: Response envelope).
fn normalize(json: &Json) -> Val {
    Val::from_plain_json(json)
}

/// One statement; the parsed body of a 2xx or of a 4xx/5xx reply.
fn post(base: &str, statement: &str, parameters: &Json) -> Json {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let body = serde_json::json!({
        "statement": statement,
        "parameters": parameters,
        "includeCounters": true,
    })
    .to_string();
    let mut response = agent
        .post(&format!("{base}/db/neo4j/query/v2"))
        .header("Content-Type", "application/json")
        .send(body.as_str())
        .expect("the request is sent");
    let text = response
        .body_mut()
        .read_to_string()
        .expect("the body reads");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

/// The envelope's `data.values` as cells. Rows are arrays aligned with
/// `data.fields`: a row shorter or longer than the field list is a refusal,
/// never padded or truncated.
fn read_rows(data: &Json, id: &str) -> Vec<Vec<Val>> {
    let width = data["fields"].as_array().expect("fields").len();
    data["values"]
        .as_array()
        .expect("values")
        .iter()
        .map(|row| {
            let cells = row.as_array().expect("a row");
            assert_eq!(
                cells.len(),
                width,
                "{id}: a row is not aligned with data.fields: {row}"
            );
            cells.iter().map(normalize).collect()
        })
        .collect()
}

/// The notification codes of a reply (ADR-1056). The spec's `notifications`
/// bullet under "Response envelope (success, 200)" says the member is "absent
/// entirely when the list is empty (a plain run carries none)", so an omitted
/// member is read as the empty list, but only when the reference list is empty:
/// where the reference raised notifications an omitted member stays absent and
/// diverges, so a dropped non-empty list is never normalized away.
fn notifications(reply: &Json, reference: &Outcome) -> Option<Vec<String>> {
    match reply.get("notifications") {
        Some(list) => Some(notification_codes(list).expect("notification codes")),
        None => match reference {
            Outcome::Rows(rows) if rows.notifications.as_deref() == Some(&[]) => Some(Vec::new()),
            _ => None,
        },
    }
}

fn run(scenario: &Scenario, reference: &Outcome) -> Outcome {
    let base = start();
    for statement in &scenario.setup {
        let reply = post(&base, statement, &Json::Object(Default::default()));
        assert!(
            reply.get("errors").is_none(),
            "{}: setup `{statement}`: {reply}",
            scenario.id
        );
    }
    let parameters: serde_json::Map<String, Json> = scenario.parameters.iter().cloned().collect();
    let reply = post(&base, &scenario.statement, &Json::Object(parameters));
    if let Some(errors) = reply.get("errors").and_then(Json::as_array) {
        let code = errors[0]["code"]
            .as_str()
            .expect("an error code")
            .to_string();
        return Outcome::Failed(Failure {
            gql_status: Some(code),
            neo4j_code: None,
        });
    }
    let data = &reply["data"];
    Outcome::Rows(Rows {
        columns: data["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|c| c.as_str().expect("a field name").to_string())
            .collect(),
        rows: read_rows(data, &scenario.id),
        query_type: None,
        namespace: None,
        counters: reply
            .get("counters")
            .map(|c| counters_from_wire(c).expect("the 11 counters")),
        notifications: notifications(&reply, reference),
    })
}

#[test]
fn http_answers_every_scenario_as_the_rust_api_does() {
    let reference = load_reference();
    let mut divergences = Vec::new();
    let mut ran = 0;
    for scenario in load_scenarios() {
        if scenario.deferred_on(SURFACE).is_some() {
            continue;
        }
        ran += 1;
        let expected = reference_for(&reference, &scenario.id);
        let got = run(&scenario, expected);
        divergences.extend(compare(&scenario.id, SURFACE, expected, &got));
    }
    assert!(ran > 0, "no scenario ran on {}", SURFACE.name());
    if let Err(message) = judge(SURFACE, &divergences) {
        panic!("{message}");
    }
}

/// This surface's normalizer keeps different values different (ADR-1054).
#[test]
fn the_plain_json_normalizer_keeps_different_values_different() {
    let v = |text: &str| normalize(&serde_json::from_str(text).unwrap());
    assert_ne!(v("1"), v("1.0"), "an integer is not a float");
    assert_ne!(v("{\"a\":null}"), v("{}"), "null is not an absent key");
    assert_ne!(v("[1,2]"), v("[2,1]"), "list order is part of the value");
}

/// A short row, a long row and a null cell are told apart (ADR-1054).
#[test]
fn a_misaligned_row_is_refused_and_a_null_cell_is_a_value() {
    let ok = serde_json::json!({"fields": ["a", "b"], "values": [[1, null]]});
    assert_eq!(read_rows(&ok, "t"), vec![vec![Val::Int(1), Val::Null]]);
    for bad in [
        serde_json::json!({"fields": ["a", "b"], "values": [[1]]}),
        serde_json::json!({"fields": ["a", "b"], "values": [[1, 2, 3]]}),
    ] {
        assert!(
            std::panic::catch_unwind(|| read_rows(&bad, "t")).is_err(),
            "{bad}"
        );
    }
}

/// The omitted-list rule reads an omitted member as empty only where the
/// reference is empty: a non-empty list HTTP drops is a divergence
/// (ADR-1056).
#[test]
fn a_dropped_non_empty_notification_list_is_not_read_as_empty() {
    let reply = serde_json::json!({ "data": {} });
    let reference = |codes: Vec<String>| {
        Outcome::Rows(Rows {
            columns: vec![],
            rows: vec![],
            query_type: None,
            namespace: None,
            counters: None,
            notifications: Some(codes),
        })
    };
    assert_eq!(notifications(&reply, &reference(vec![])), Some(vec![]));
    let raised = reference(vec![
        "Neo.ClientNotification.Statement.CartesianProduct".into()
    ]);
    assert_eq!(notifications(&reply, &raised), None);
    let got = Outcome::Rows(Rows {
        columns: vec![],
        rows: vec![],
        query_type: None,
        namespace: None,
        counters: None,
        notifications: notifications(&reply, &raised),
    });
    let found = compare("t", SURFACE, &raised, &got);
    assert!(
        found
            .iter()
            .any(|d| d.field == relate_test_support::parity::Field::Notifications),
        "{found:?}"
    );
}
