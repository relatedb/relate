//! A served store must not grow under a steady request mix (ADR-1062). A
//! real HTTP server on a loopback port takes four request kinds in a loop
//! under the counting allocator (the server's connection threads count too:
//! the allocator is process-wide), and live heap bytes must stay flat across
//! rounds after a warm-up.
//!
//! One `#[test]`: a second test thread would add its own allocations to every
//! reading. The judge reads a series by the smaller of its two half-lifts, so
//! a one-time table step moves only one half and a per-request leak moves
//! both; it first has to read a synthetic leak red.

#![forbid(unsafe_code)]

use std::net::TcpListener;
use std::sync::Arc;

use relate::Database;
use relate_auth::AuthConfig;
use relate_http::{serve, HttpConfig};
use relate_test_support::counting_alloc::{
    assert_seeded_leak_reads_red, growth, live_series, Counting, FLAT_BUDGET,
};
use relate_test_support::loopback::{exchange, post, request, LOOPBACK_HOST};

#[global_allocator]
static ALLOC: Counting = Counting;

const WARM: usize = 400;
const ROUNDS: usize = 8;
const REQUESTS_PER_ROUND: usize = 100;

fn start() -> u16 {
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
    port
}

fn statement(port: u16, cypher: &str) -> (u16, String) {
    let body = serde_json::json!({ "statement": cypher }).to_string();
    exchange(port, post("/db/neo4j/query/v2", &body, None).as_bytes())
}

/// The parsed response of a statement that ran: the `data.values` rows it returned.
fn rows(body: &str) -> usize {
    let doc: serde_json::Value = serde_json::from_str(body).expect("the response is JSON");
    assert!(doc.get("errors").is_none(), "the statement ran: {body}");
    doc["data"]["values"]
        .as_array()
        .unwrap_or_else(|| panic!("the response carries rows: {body}"))
        .len()
}

/// One named request body: the work a client repeats.
struct Case {
    name: &'static str,
    body: fn(u16),
}

const CASES: [Case; 4] = [
    Case {
        name: "a read statement",
        body: |port| {
            let (status, body) = statement(port, "MATCH (n:N) WHERE n.p % 7 = 0 RETURN n.p");
            assert_eq!(status, 200);
            // 1000 seeded nodes, p = 1..=1000: 142 of them are multiples of 7.
            assert_eq!(rows(&body), 142);
        },
    },
    Case {
        name: "a write statement that creates and deletes",
        body: |port| {
            let (status, body) = statement(port, "CREATE (n:Tmp {p: 1}) WITH n DELETE n");
            assert_eq!(status, 200);
            assert_eq!(rows(&body), 0);
        },
    },
    Case {
        name: "a statement the engine refuses",
        body: |port| {
            let (status, body) = statement(port, "THIS IS NOT CYPHER");
            assert_eq!(status, 400);
            let doc: serde_json::Value = serde_json::from_str(&body).expect("the refusal is JSON");
            assert!(doc["errors"][0]["code"].is_string(), "{body}");
        },
    },
    Case {
        name: "the discovery document",
        body: |port| {
            let (status, body) = exchange(
                port,
                request("GET", "/", LOOPBACK_HOST, &[("connection", "close")]).as_bytes(),
            );
            assert_eq!(status, 200);
            let doc: serde_json::Value = serde_json::from_str(&body).expect("the document is JSON");
            assert!(doc.as_object().is_some_and(|o| !o.is_empty()), "{body}");
        },
    },
];

/// Live bytes after each round, on a store seeded with 1000 nodes.
fn series(body: &dyn Fn(u16)) -> Vec<i64> {
    let port = start();
    let (status, seed) = statement(port, "UNWIND range(1, 1000) AS i CREATE (:N {p: i})");
    assert_eq!(status, 200, "the seed statement runs");
    assert_eq!(rows(&seed), 0);
    live_series(WARM, ROUNDS, REQUESTS_PER_ROUND, || body(port))
}

const FIX: &str = "A served request mix keeps memory after the requests finished (ADR-1062). \
Fix what the surface retains (a per-connection or per-request structure the close leaves behind); \
never raise FLAT_BUDGET or drop a case to pass. A leak you cannot fix is escalated to the human \
driver with this output.";

#[test]
fn a_served_store_stays_flat_under_requests() {
    assert_seeded_leak_reads_red(WARM, ROUNDS, REQUESTS_PER_ROUND);
    let mut failures = Vec::new();
    for case in &CASES {
        let readings = series(&case.body);
        let g = growth(&readings);
        eprintln!(
            "{}: growth {g} B over {ROUNDS} rounds of {REQUESTS_PER_ROUND} requests",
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
