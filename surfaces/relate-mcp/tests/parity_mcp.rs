//! The MCP runner of the cross-surface parity gate (ADR-1054): every
//! scenario of the shared set goes through `tools/call` (`read_cypher`, or
//! `write_cypher` for a statement the reference classifies as a write)
//! on the streamable-HTTP handler and is compared with the committed
//! reference.
//!
//! The normalizer applies only what `docs/api/mcp/spec.md` documents for the
//! two cypher tools: the canonical wire envelope `{"columns": [...],
//! "rows": [{column: value}], ...}` with plain JSON values (a JSON integer
//! is an integer, a number with a fraction is a float, an object a map, an
//! array a list), and a failed call as `isError` with a text message. The
//! envelope carries no query type or namespace and a failure carries no
//! code: contract gaps recorded in `KNOWN_DIVERGENCES` with their ticket.

#![forbid(unsafe_code)]

use relate::Database;
use relate_mcp::{handle_http, McpServer, McpServerConfig};
use relate_test_support::parity::{
    compare, counters_from_wire, judge, load_reference, load_scenarios, notification_codes,
    reference_for, Failure, Outcome, Rows, Scenario, Surface, Val,
};
use serde_json::{json, Value as Json};

const SURFACE: Surface = Surface::Mcp;

fn normalize(json: &Json) -> Val {
    Val::from_plain_json(json)
}

/// One tool call: the tool result's text and its `isError` flag.
fn call(server: &McpServer, tool: &str, statement: &str, parameters: &Json) -> (String, bool) {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": {"statement": statement, "parameters": parameters}},
    });
    let reply = handle_http(server, "POST", None, &body.to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply: Json = serde_json::from_str(&reply.body).expect("a JSON-RPC reply");
    let result = &reply["result"];
    (
        result["content"][0]["text"]
            .as_str()
            .expect("a text content")
            .to_string(),
        result["isError"].as_bool().expect("isError"),
    )
}

/// The envelope's rows as cells in column order. A row that lacks a column's
/// member is a refusal, never a null: null is a value, an absent key is not.
fn read_rows(envelope: &Json, columns: &[String], id: &str) -> Vec<Vec<Val>> {
    envelope["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| {
            let members = row.as_object().expect("a row object").len();
            assert_eq!(
                members,
                columns.len(),
                "{id}: a row has {members} members for {} columns: {row}",
                columns.len()
            );
            columns
                .iter()
                .map(|c| {
                    normalize(
                        row.get(c.as_str())
                            .unwrap_or_else(|| panic!("{id}: a row lacks column {c}")),
                    )
                })
                .collect()
        })
        .collect()
}

fn run(scenario: &Scenario, reference: &Outcome) -> Outcome {
    let server = McpServer::new(
        Database::open(":memory:").unwrap(),
        McpServerConfig::default(),
    )
    .unwrap();
    let none = Json::Object(Default::default());
    for statement in &scenario.setup {
        let (text, is_error) = call(&server, "write_cypher", statement, &none);
        assert!(!is_error, "{}: setup `{statement}`: {text}", scenario.id);
    }
    // The tool is the statement's own kind, read from the reference's query type.
    let tool = match reference {
        Outcome::Rows(rows) if rows.query_type.as_deref() == Some("r") => "read_cypher",
        Outcome::Rows(_) => "write_cypher",
        Outcome::Failed(_) => "read_cypher",
    };
    let parameters: serde_json::Map<String, Json> = scenario.parameters.iter().cloned().collect();
    let (text, is_error) = call(
        &server,
        tool,
        &scenario.statement,
        &Json::Object(parameters),
    );
    if is_error {
        return Outcome::Failed(Failure {
            gql_status: None,
            neo4j_code: None,
        });
    }
    let envelope: Json =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"));
    let columns: Vec<String> = envelope["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .map(|c| c.as_str().expect("a column name").to_string())
        .collect();
    let rows = read_rows(&envelope, &columns, &scenario.id);
    Outcome::Rows(Rows {
        columns,
        rows,
        query_type: None,
        namespace: None,
        counters: Some(counters_from_wire(&envelope["stats"]).expect("the 11 counters")),
        notifications: Some(
            notification_codes(&envelope["notifications"]).expect("notification codes"),
        ),
    })
}

#[test]
fn mcp_answers_every_scenario_as_the_rust_api_does() {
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
fn the_wire_json_normalizer_keeps_different_values_different() {
    let v = |text: &str| normalize(&serde_json::from_str(text).unwrap());
    assert_ne!(v("1"), v("1.0"), "an integer is not a float");
    assert_ne!(v("{\"a\":null}"), v("{}"), "null is not an absent key");
    assert_ne!(v("[1,2]"), v("[2,1]"), "list order is part of the value");
}

/// A dropped column member must not read as null (ADR-1054).
#[test]
fn a_row_that_drops_a_column_is_refused_not_read_as_null() {
    let columns = vec!["a".to_string(), "b".to_string()];
    let with_null = json!({"rows": [{"a": 1, "b": null}]});
    assert_eq!(
        read_rows(&with_null, &columns, "t"),
        vec![vec![Val::Int(1), Val::Null]]
    );
    for bad in [
        json!({"rows": [{"a": 1}]}),
        json!({"rows": [{"a": 1, "b": 2, "c": 3}]}),
        json!({"rows": [{"a": 1, "c": 3}]}),
    ] {
        assert!(
            std::panic::catch_unwind(|| read_rows(&bad, &columns, "t")).is_err(),
            "{bad}"
        );
    }
}
