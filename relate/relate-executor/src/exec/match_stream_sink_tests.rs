//! ADR-1055's differential: a `MATCH` feeding the terminal `RETURN` streams
//! its rows into the consumer, and every statement answers exactly what the
//! collected form answers — columns, rows, order and the error — over data
//! whose shape varies (nulls, duplicates, parallel and reversed relationships),
//! with the statements that must decline the route pinned beside them.

use std::collections::BTreeMap;

use relate_core::{Result, Value};

use super::match_stream_sink::{with_stream_match_disabled, STREAM_SINKS_OPENED};
use super::test_support::{exec_autocommit, run_planned_streaming};
use crate::consumer::{BatchFlow, RowConsumer, StreamSink};
use crate::graph::Graph;

#[derive(Default)]
struct Collect {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    batches: usize,
}

impl RowConsumer for Collect {
    fn columns(&mut self, columns: &[String]) -> Result<()> {
        assert!(self.columns.is_empty(), "the columns go out once");
        self.columns = columns.to_vec();
        Ok(())
    }

    fn batch(&mut self, rows: Vec<Vec<Value>>) -> Result<BatchFlow> {
        self.batches += 1;
        self.rows.extend(rows);
        Ok(BatchFlow::Continue)
    }
}

/// What one run gave: the columns and rows, or the error text, and whether
/// the statement opened a streaming sink.
fn run(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
    streams: bool,
) -> (Outcome, bool) {
    let plan = relate_planner::plan(relate_front::parse_and_lower(cypher).unwrap(), &mut |_| {
        false
    })
    .unwrap();
    let opened_before = STREAM_SINKS_OPENED.with(std::cell::Cell::get);
    let answer = || {
        let mut consumer = Collect::default();
        let mut sink = StreamSink::new(&mut consumer);
        match run_planned_streaming(g, &plan, cypher, params, &mut sink) {
            Ok(_) => Outcome::Rows(
                std::mem::take(&mut consumer.columns),
                std::mem::take(&mut consumer.rows),
            ),
            Err(error) => Outcome::Error(error.to_string()),
        }
    };
    let outcome = if streams {
        answer()
    } else {
        with_stream_match_disabled(answer)
    };
    let opened = STREAM_SINKS_OPENED.with(std::cell::Cell::get) > opened_before;
    (outcome, opened)
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Rows(Vec<String>, Vec<Vec<Value>>),
    Error(String),
}

fn graph() -> Graph {
    let g = Graph::default();
    // Varied data: integer and null properties, a label with no relationships,
    // parallel relationships and both directions, more rows than one batch.
    exec_autocommit(
        &g,
        "UNWIND range(1, 300) AS i CREATE (:N {i: i, g: i % 3, s: 's' + toString(i)})",
    )
    .unwrap();
    exec_autocommit(&g, "UNWIND range(1, 30) AS i CREATE (:N {i: 1000 + i})").unwrap();
    exec_autocommit(&g, "UNWIND range(1, 20) AS i CREATE (:Lonely {i: i})").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 2500) AS x \
         MATCH (a:N {i: x % 300 + 1}), (b:N {i: (x * 7) % 300 + 1}) \
         CREATE (a)-[:R {w: x, k: CASE WHEN x % 5 = 0 THEN null ELSE x % 4 END}]->(b)",
    )
    .unwrap();
    g
}

const STREAMS: &[&str] = &[
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b, r.w AS w",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, r.k AS k, b.s AS s",
    // Whole entities carry their properties, as the projection path's do.
    "MATCH (a:N)-[r:R]->(b:N) RETURN a, r, b",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a, r, b SKIP 1000 LIMIT 700",
    "MATCH p = (a:N)-[r:R]->(b:N) RETURN p LIMIT 1500",
    "MATCH (a:N)-[r:R]->(b:N) RETURN {from: a, rel: r, nodes: [a, b]} AS m LIMIT 300",
    "MATCH (a:N)<-[r:R]-(b:N) RETURN a.i AS a, b.i AS b",
    "MATCH (a:N)-[r:R]->(b:N) WHERE r.w % 3 = 0 RETURN a.i AS a, b.i AS b, r.w AS w",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i + b.i AS total, r.w AS w",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b LIMIT 7",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP 1500",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP 1023 LIMIT 2",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP 1024 LIMIT 1024",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP 2400 LIMIT 500",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b LIMIT 100000",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP 9000",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b LIMIT 1 + 1",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b SKIP $skip LIMIT $limit",
    "MATCH (a:N)-[:R]->(b:N)-[r:R]->(c:N) RETURN a.i AS a, c.i AS c LIMIT 1500",
    "MATCH (a:N) OPTIONAL MATCH (a)-[r:R]->(b:Lonely) RETURN a.i AS a, b.i AS b",
    "MATCH (a:N)-[r:R]->(b:N) WITH a, b RETURN a.i AS a, b.i AS b LIMIT 600",
    "MATCH (a:N)-[r:R]->(b:N) WITH a.i AS ai, b.i AS bi RETURN ai, bi SKIP 700 LIMIT 700",
    // An error in a row outside the page does not fail the answer: the page
    // cuts before the projection evaluates.
    "MATCH (a:N)-[r:R]->(b:N) RETURN 10 / (a.g - 5) AS q SKIP 2500",
    "MATCH (a:N)-[r:R]->(b:N) RETURN 10 / (a.i - 150) AS q SKIP 2499 LIMIT 1",
    // An error inside the page fails identically on both routes.
    "MATCH (a:N)-[r:R]->(b:N) RETURN 10 / (a.i - a.i) AS q LIMIT 5",
];

/// A provably empty page opens the count-only sink; the answer must equal
/// the collected form's.
const EMPTY_PAGES: &[&str] = &[
    "MATCH (a:N)-[r:R]->(b:N) RETURN 10 / (a.g - 5) AS q LIMIT 0",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, 1 AS one LIMIT 0",
];

/// The shapes that keep the collected form: the route declines and the answer
/// is whatever the held path gives.
const DECLINES: &[&str] = &[
    "MATCH (a:N)-[r:R]->(b:N) RETURN DISTINCT a.g AS g",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a ORDER BY a",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.g AS g, count(*) AS c",
    "MATCH (a:N)-[r:R]->(b:N) RETURN * LIMIT 50",
    "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a LIMIT toInteger(rand() * 10) + 1",
];

fn params() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("skip".to_owned(), Value::Int(10)),
        ("limit".to_owned(), Value::Int(1100)),
    ])
}

#[test]
fn a_streamed_match_answers_what_the_collected_form_answers() {
    let g = graph();
    let params = params();
    let mut declined = Vec::new();
    for cypher in STREAMS {
        let (collected, collected_opened) = run(&g, cypher, &params, false);
        let (streamed, opened) = run(&g, cypher, &params, true);
        assert!(
            !collected_opened,
            "{cypher}: the switch runs the collected form"
        );
        if !opened {
            declined.push(*cypher);
        }
        assert_eq!(streamed, collected, "{cypher}");
    }
    assert!(
        declined.is_empty(),
        "declined the streaming route: {declined:#?}"
    );
}

#[test]
fn the_shapes_that_collect_keep_collecting() {
    let g = graph();
    let params = params();
    for cypher in DECLINES {
        let (collected, _) = run(&g, cypher, &params, false);
        let (streamed, opened) = run(&g, cypher, &params, true);
        assert!(!opened, "{cypher}: no streaming sink opens");
        // A `rand()` bound answers differently on every run.
        if !cypher.contains("rand()") {
            assert_eq!(streamed, collected, "{cypher}");
        }
    }
}

#[test]
fn an_empty_page_answers_what_the_collected_form_answers() {
    let g = graph();
    for cypher in EMPTY_PAGES {
        let (collected, _) = run(&g, cypher, &params(), false);
        let (streamed, _) = run(&g, cypher, &params(), true);
        assert_eq!(streamed, collected, "{cypher}");
    }
}
