//! Work between cancellation polls on a hub read (verification gate P5).
//!
//! A shortest-path search reads a hub's relationships in batches and ticks
//! the statement's cancellation window once per batch (ADR-0757). A batch
//! whose tick goes missing reads the whole hub without ever observing a
//! cancellation, and no test that never cancels can tell: the answer is the
//! same. The engine's poll-gap counter (`relate-executor`, `test-hooks`)
//! counts the relationships read since the last budget poll and since the
//! last token read; this test runs shortest-path searches over hubs far
//! wider than one batch and one sampling window, with no token cancelled, and
//! asserts the counter's largest gaps stay inside the bounds the engine's
//! own constants promise (one batch between polls, one sampling window plus
//! one batch between token reads).
//!
//! The uncancelled counter cannot see a tick skipped only while a token is
//! cancelled (B271's form), so the test also cancels deterministically: the
//! seam cancels the statement's token once a set number of relationships have
//! been read, and the statement must end `Cancelled` with no more than one
//! window plus one batch read after that point. No thread, no clock. That
//! check is the gate; the uncancelled gaps are a secondary guard.
//!
//! The bounds are read from the engine, never copied here. The hub widths
//! are fixed and asserted against those bounds so the test cannot shrink
//! under a window and go vacuous, and the counter must have seen at least
//! every hub's relationships.

#[path = "common/mod.rs"]
mod common;

use common::fixtures::connection;
use relate_executor::{
    cancel_after_relationships, poll_gaps, take_relationships_read_after_cancel,
};

/// Leaves on each hub. Well past the engine's window plus a batch (the
/// assert in the test pins that), so a skipped tick shows as a gap of the
/// hub's width.
const HUB_DEGREE: usize = 6_000;
/// The searches. The sink is two hops from the hub through any leaf, so a
/// search from the hub must read the hub's whole first level before it can
/// find the sink, and one towards the hub reads it from the far side.
const QUERIES: [&str; 4] = [
    "MATCH (h:Hub), (s:Sink) MATCH p = shortestPath((h)-[:E|F*]->(s)) RETURN length(p) AS len",
    "MATCH (h:Hub), (s:Sink) MATCH p = allShortestPaths((h)-[:E|F*]->(s)) RETURN length(p) AS len",
    "MATCH (h:Hub), (s:Sink) MATCH p = shortestPath((s)<-[:E|F*]-(h)) RETURN length(p) AS len",
    "MATCH (h:Hub), (s:Sink) MATCH p = shortestPath((h)-[:E|F*]-(s)) RETURN length(p) AS len",
];

#[test]
fn hub_reads_poll_between_batches_and_inside_every_window() {
    let (_, batch, token_bound) = poll_gaps();
    assert!(
        HUB_DEGREE as u64 > token_bound,
        "the hub ({HUB_DEGREE}) must be wider than the largest allowed gap ({token_bound})"
    );
    let mut conn = connection();
    conn.query("CREATE (:Hub {id: 0}), (:Sink {id: -1})")
        .unwrap();
    conn.query(&format!(
        "UNWIND range(1, {}) AS i CREATE (:Leaf {{id: i}})",
        HUB_DEGREE - 1
    ))
    .unwrap();
    conn.query("MATCH (h:Hub), (l:Leaf) CREATE (h)-[:E]->(l)")
        .unwrap();
    conn.query("MATCH (s:Sink), (l:Leaf) CREATE (l)-[:F]->(s)")
        .unwrap();

    let (before, _, _) = poll_gaps();
    for query in QUERIES {
        conn.query(query).unwrap();
    }
    let (after, _, _) = poll_gaps();
    assert!(
        after.relationships_read - before.relationships_read >= HUB_DEGREE as u64,
        "the searches read {} relationships; fewer than one hub, so the gate saw no hub read",
        after.relationships_read - before.relationships_read
    );
    assert!(
        after.max_between_polls <= batch,
        "a shortest-path read went {} relationships between two budget polls; the engine \
         promises at most one batch ({batch}). A batch of the hop reader lost its tick \
         (`cancel_ticks_n`, ADR-0757): restore it, never widen the bound",
        after.max_between_polls
    );
    assert!(
        after.max_between_token_reads <= token_bound,
        "a shortest-path read went {} relationships between two reads of the cancellation \
         token; the engine promises at most one sampling window plus one batch \
         ({token_bound}). Restore the tick, never widen the bound",
        after.max_between_token_reads
    );

    // The cancel point: a quarter of the way through the hub.
    let cancel_at = (HUB_DEGREE / 4) as u64;
    for query in QUERIES {
        cancel_after_relationships(cancel_at);
        let outcome = conn.query(query);
        let read_after = take_relationships_read_after_cancel()
            .unwrap_or_else(|| panic!("{query}: the armed cancel never fired; no hub read"));
        let error = outcome.expect_err("a statement cancelled mid-read must not complete");
        common::cancel::assert_cancelled(&error, query);
        assert!(
            read_after <= token_bound,
            "{query}: {read_after} relationships were read after the cancel point; the engine \
             promises at most one sampling window plus one batch ({token_bound}). A batch of \
             the hop reader lost its tick (`cancel_ticks_n`, ADR-0757): restore it, never \
             widen the bound"
        );
    }
}
