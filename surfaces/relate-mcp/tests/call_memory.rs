//! A served MCP session must not grow under a steady call mix (ADR-1062).
//! The Streamable-HTTP handler takes four call kinds in a loop under the
//! counting allocator, and live heap bytes must stay flat across rounds
//! after a warm-up (the shared judge in `relate_test_support::counting_alloc`).
//!
//! One `#[test]`: the allocator is process-global, so a second test thread
//! would add its own allocations to every reading.

#![forbid(unsafe_code)]

use relate::Database;
use relate_auth::AuthConfig;
use relate_mcp::{handle_http, McpServer, McpServerConfig};
use relate_test_support::counting_alloc::{
    assert_seeded_leak_reads_red, growth, live_series, Counting, FLAT_BUDGET,
};
use serde_json::json;

#[global_allocator]
static ALLOC: Counting = Counting;

const WARM: usize = 400;
const ROUNDS: usize = 8;
const CALLS_PER_ROUND: usize = 100;

fn server() -> McpServer {
    McpServer::new(
        Database::open(":memory:").unwrap(),
        McpServerConfig {
            auth: AuthConfig::None,
            ..McpServerConfig::default()
        },
    )
    .unwrap()
}

fn rpc(server: &McpServer, body: serde_json::Value) -> (u16, String) {
    let response = handle_http(server, "POST", None, &body.to_string());
    (response.status, response.body)
}

fn tool(server: &McpServer, name: &str, statement: &str) -> String {
    let (status, body) = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": {"statement": statement}}}),
    );
    assert_eq!(status, 200, "{name}: {statement}");
    body
}

/// The rows a `read_cypher` or `write_cypher` result carries: the tool result's text is the
/// statement's JSON answer.
fn rows(body: &str) -> usize {
    let rpc: serde_json::Value = serde_json::from_str(body).expect("the response is JSON");
    assert_eq!(rpc["result"]["isError"], false, "{body}");
    let text = rpc["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("the result carries text: {body}"));
    let answer: serde_json::Value = serde_json::from_str(text).expect("the text is JSON");
    answer["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("the answer carries rows: {text}"))
        .len()
}

/// One named call body: the work a client repeats.
struct Case {
    name: &'static str,
    body: fn(&McpServer),
}

const CASES: [Case; 4] = [
    Case {
        name: "a read_cypher call",
        body: |s| {
            // The tool caps a result at 100 rows, so the statement stays under it: the
            // multiples of 7 up to 350 are 50 of the seeded p = 1..=1000.
            let body = tool(
                s,
                "read_cypher",
                "MATCH (n:N) WHERE n.p % 7 = 0 AND n.p <= 350 RETURN n.p",
            );
            assert_eq!(rows(&body), 50);
        },
    },
    Case {
        name: "a write_cypher call that creates and deletes",
        body: |s| {
            let body = tool(s, "write_cypher", "CREATE (n:Tmp {p: 1}) WITH n DELETE n");
            assert_eq!(rows(&body), 0);
        },
    },
    Case {
        name: "a call the engine refuses",
        body: |s| {
            let body = tool(s, "read_cypher", "THIS IS NOT CYPHER");
            assert!(body.contains(r#""isError":true"#), "{body}");
        },
    },
    Case {
        name: "a ping",
        body: |s| {
            let (status, body) = rpc(s, json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}));
            assert_eq!(status, 200);
            let doc: serde_json::Value = serde_json::from_str(&body).expect("the reply is JSON");
            assert!(doc["result"].is_object(), "{body}");
        },
    },
];

/// Live bytes after each round, on a store seeded with 1000 nodes.
fn series(body: &dyn Fn(&McpServer)) -> Vec<i64> {
    let s = server();
    let seed = tool(
        &s,
        "write_cypher",
        "UNWIND range(1, 1000) AS i CREATE (:N {p: i})",
    );
    assert_eq!(rows(&seed), 0, "the seed statement runs: {seed}");
    live_series(WARM, ROUNDS, CALLS_PER_ROUND, || body(&s))
}

const FIX: &str = "A served MCP call mix keeps memory after the calls finished (ADR-1062). \
Fix what the surface retains (a per-call or per-session structure the response leaves behind); \
never raise FLAT_BUDGET or drop a case to pass. A leak you cannot fix is escalated to the human \
driver with this output.";

#[test]
fn a_served_session_stays_flat_under_calls() {
    assert_seeded_leak_reads_red(WARM, ROUNDS, CALLS_PER_ROUND);
    let mut failures = Vec::new();
    for case in &CASES {
        let readings = series(&case.body);
        let g = growth(&readings);
        eprintln!(
            "{}: growth {g} B over {ROUNDS} rounds of {CALLS_PER_ROUND} calls",
            case.name
        );
        if g > FLAT_BUDGET {
            failures.push(format!(
                "{}: grew {g} B (budget {FLAT_BUDGET} B), readings {readings:?}",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}\n{FIX}", failures.join("\n"));
}
