//! ADR-0682: the terminal `RETURN` hands its batches to the caller's
//! consumer.
//!
//! `Connection::query_streaming` runs a statement with a batch consumer:
//! the columns once, then bounded batches, and the summary after the last.
//! A map-each-row terminal streams — two million rows answer under a pool
//! that cannot hold them — while the materialized shapes (a `UNION`, a
//! breaker, a write, `EXPLAIN`, a catalog command) replay through the same
//! consumer and answer exactly what `query` answers. A consumer answering
//! `Stop` ends the walk and cancels the statement — except after an
//! auto-commit write, which has already committed: there `Stop` discards
//! the rows not yet sent and the statement answers `Ok`.

use crate::common;

use relate::{BatchFlow, CancelToken, StreamEvent, Value};

/// The workspace budget the streaming pin runs under: generous for a few
/// batches, impossible for the two-million-row answer collected.
const BUDGET: u64 = 16 << 20;

/// Collect a `query_streaming` answer: the announced columns and every
/// delivered row, beside the summary the call returns.
fn collect(
    conn: &mut relate::Connection,
    statement: &str,
) -> (Vec<String>, Vec<Vec<Value>>, relate::QueryResult) {
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let summary = conn
        .query_streaming(statement, Default::default(), CancelToken::new(), |event| {
            match event {
                StreamEvent::Columns(announced) => columns = announced,
                StreamEvent::Batch(batch) => rows.extend(batch),
            }
            Ok(BatchFlow::Continue)
        })
        .unwrap();
    (columns, rows, summary)
}

/// A consumer that answers `Stop` at the first batch, counting the rows it
/// was handed (the one stop consumer every stop test below shares).
fn stop_at_first_batch(
    delivered: &mut usize,
) -> impl FnMut(StreamEvent) -> relate::Result<BatchFlow> + '_ {
    move |event| {
        if let StreamEvent::Batch(batch) = event {
            *delivered += batch.len();
            return Ok(BatchFlow::Stop);
        }
        Ok(BatchFlow::Continue)
    }
}

/// Two million generated rows stream to the consumer under the 16 MiB pool
/// that the collected answer could never fit: the terminal pulls the next
/// batch only after the consumer returned from the previous one, so the
/// statement's peak is a few batches, not the answer. This is the
/// ADR-0682 memory proof — the consumer retains nothing, so nothing
/// input-proportional is ever held.
#[test]
fn a_streaming_terminal_answers_two_million_rows_under_a_small_pool() {
    let mut c = common::fixtures::workspace_capped(BUDGET);
    let mut columns = Vec::new();
    let mut seen = 0usize;
    let mut batches = 0usize;
    let summary = c
        .query_streaming(
            "UNWIND range(1, 2_000_000) AS i RETURN i",
            Default::default(),
            CancelToken::new(),
            |event| {
                match event {
                    StreamEvent::Columns(announced) => columns = announced,
                    StreamEvent::Batch(batch) => {
                        batches += 1;
                        seen += batch.len();
                    }
                }
                Ok(BatchFlow::Continue)
            },
        )
        .unwrap();
    assert_eq!(columns, ["i"]);
    assert_eq!(seen, 2_000_000);
    assert!(batches > 1, "the answer arrived in bounded batches");
    assert!(summary.rows.is_empty(), "the consumer has the rows");
    assert_eq!(summary.header.columns, ["i"]);
    assert_eq!(summary.header.column_types, ["INTEGER"]);
}

/// A paged terminal over two million generated rows delivers the page's
/// rows exactly — the first row after the skip, the limit's count — under
/// the small pool. The routing itself is pinned by `streams_terminal`'s
/// shape table in the executor (`project_maps_each_row_tests.rs`): this
/// generated source already pages cheaply on the materialized path, so
/// the pool alone does not tell the two routes apart.
#[test]
fn a_paged_streaming_terminal_answers_under_a_small_pool() {
    let mut c = common::fixtures::workspace_capped(BUDGET);
    let mut seen = 0usize;
    let mut batches = 0usize;
    let mut first = None;
    let mut columns = Vec::new();
    let summary = c
        .query_streaming(
            "UNWIND range(1, 2_000_000) AS i RETURN i SKIP 10 LIMIT 1_900_000",
            Default::default(),
            CancelToken::new(),
            |event| {
                match event {
                    StreamEvent::Columns(announced) => columns = announced,
                    StreamEvent::Batch(batch) => {
                        first.get_or_insert_with(|| batch[0].clone());
                        batches += 1;
                        seen += batch.len();
                    }
                }
                Ok(BatchFlow::Continue)
            },
        )
        .unwrap();
    assert_eq!(columns, ["i"]);
    assert_eq!(seen, 1_900_000);
    assert_eq!(first, Some(vec![Value::Int(11)]));
    assert!(batches > 1, "the page arrived in bounded batches");
    assert!(summary.rows.is_empty(), "the consumer has the rows");
}

/// A paged terminal answers what `query` answers at every page edge: the
/// skip and limit falling inside one batch, on a batch boundary, past the
/// answer, a zero limit, a skip-only and a limit-only page, and a
/// `RETURN *` whose columns the first batch names.
#[test]
fn a_paged_terminal_answers_what_query_answers() {
    let mut c = common::fixtures::connection();
    common::rows::run(
        &mut c,
        "UNWIND range(1, 3000) AS i CREATE (:N {i: i, m: i % 7})",
    );
    let pages = [
        "SKIP 0",
        "LIMIT 0",
        "LIMIT 5",
        "SKIP 5",
        "SKIP 5 LIMIT 5",
        "SKIP 1023 LIMIT 2",
        "SKIP 1024 LIMIT 1024",
        "SKIP 1000 LIMIT 1100",
        "SKIP 2999 LIMIT 10",
        "SKIP 3000",
        "SKIP 5000 LIMIT 10",
        "LIMIT 3000",
        "LIMIT 100000",
        "SKIP 1 + 1 LIMIT 2 * 3",
    ];
    for page in pages {
        // The generated source projects bindings per batch (no sink in
        // front of it), the match sources land projected rows: both feed
        // the one window.
        let generated = format!("UNWIND range(1, 3000) AS i RETURN i {page}");
        let expected = common::rows::run(&mut c, &generated);
        let (columns, rows, summary) = collect(&mut c, &generated);
        assert_eq!(columns, expected.header.columns, "{generated}");
        assert_eq!(
            summary.header.column_types, expected.header.column_types,
            "{generated}"
        );
        assert_eq!(rows, expected.rows, "{generated}");
        for projection in ["n.i AS i, n.m AS m", "n.i AS i", "*"] {
            let statement = format!("MATCH (n:N) RETURN {projection} {page}");
            let expected = common::rows::run(&mut c, &statement);
            let (columns, rows, summary) = collect(&mut c, &statement);
            assert_eq!(columns, expected.header.columns, "{statement}");
            assert_eq!(
                summary.header.column_types, expected.header.column_types,
                "{statement}"
            );
            assert_eq!(rows, expected.rows, "{statement}");
            assert!(summary.rows.is_empty(), "{statement}");
        }
    }
}

/// The materialized shapes replay through the consumer and answer exactly
/// what `query` answers: a `UNION ALL`, a distinct `UNION`, an unlimited
/// `ORDER BY`, an aggregation and a `USE`-routed statement.
#[test]
fn the_materialized_shapes_answer_what_query_answers() {
    let mut c = common::fixtures::connection();
    common::rows::run(
        &mut c,
        "UNWIND range(1, 100) AS i CREATE (:N {i: i, m: i % 7})",
    );
    let statements = [
        "MATCH (n:N) RETURN n.i AS i UNION ALL MATCH (n:N) RETURN n.i + 1000 AS i",
        "MATCH (n:N) RETURN n.m AS m UNION MATCH (n:N) RETURN n.m AS m",
        "MATCH (n:N) RETURN n.i AS i ORDER BY i DESC",
        "MATCH (n:N) RETURN n.m AS m, count(n) AS c ORDER BY m",
        // A `USE` lands: its namespace is known only from the result.
        "USE neo4j MATCH (n:N) RETURN n.i AS i",
    ];
    for statement in statements {
        let expected = common::rows::run(&mut c, statement);
        let (columns, rows, summary) = collect(&mut c, statement);
        assert_eq!(columns, expected.header.columns, "{statement}");
        assert_eq!(rows, expected.rows, "{statement}");
        assert!(summary.rows.is_empty(), "{statement}");
        assert_eq!(summary.header.column_types, expected.header.column_types);
    }
}

/// A consumer answering `Stop` ends the walk and cancels the statement:
/// the error is the cancellation contract's, the generator produced
/// nothing further, and the connection stays usable.
#[test]
fn a_stop_answer_ends_the_walk_and_cancels_the_statement() {
    let mut c = common::fixtures::connection();
    let mut delivered = 0usize;
    let error = c
        .query_streaming(
            "UNWIND range(1, 1_000_000) AS i RETURN i",
            Default::default(),
            CancelToken::new(),
            stop_at_first_batch(&mut delivered),
        )
        .expect_err("a stopped consumer cancels the statement");
    assert!(matches!(error, relate::Error::Cancelled), "{error:?}");
    assert!(
        delivered <= relate_executor::BATCH_ROWS,
        "the walk ended at the first batch"
    );
    let after = common::rows::run(&mut c, "RETURN 1 AS one");
    assert_eq!(after.rows, vec![vec![Value::Int(1)]]);
}

/// `Stop` while a committed auto-commit write's rows replay is a discard,
/// not a cancel (Neo4j's `DISCARD` after the commit): the statement answers
/// `Ok`, its summary carries the commit bookmark and the counters, the rows
/// not yet sent are dropped, and the write is durable.
#[test]
fn a_stop_during_the_replay_of_a_committed_write_discards_the_rest() {
    let mut c = common::fixtures::connection();
    let mut delivered = 0usize;
    let summary = c
        .query_streaming(
            "UNWIND range(1, 3000) AS i CREATE (:D {i: i}) RETURN i",
            Default::default(),
            CancelToken::new(),
            stop_at_first_batch(&mut delivered),
        )
        .expect("a stop after the commit is a discard, not a cancel");
    assert_eq!(
        delivered,
        relate_executor::BATCH_ROWS,
        "the replay ended at the first batch"
    );
    assert!(summary.bookmark.is_some(), "the summary reports the commit");
    assert_eq!(summary.stats.nodes_created, 3000);
    assert!(summary.rows.is_empty());
    assert_eq!(
        common::rows::count(&mut c, "MATCH (d:D) RETURN count(*) AS c"),
        3000
    );
}

/// A read-only statement that replays (a breaker the engine does not
/// stream) committed nothing: `Stop` still cancels it.
#[test]
fn a_stop_during_the_replay_of_a_read_still_cancels() {
    let mut c = common::fixtures::connection();
    let mut delivered = 0usize;
    let error = c
        .query_streaming(
            "UNWIND range(1, 3000) AS i RETURN i ORDER BY i DESC",
            Default::default(),
            CancelToken::new(),
            stop_at_first_batch(&mut delivered),
        )
        .expect_err("a stopped read is cancelled");
    assert!(matches!(error, relate::Error::Cancelled), "{error:?}");
    assert_eq!(
        delivered,
        relate_executor::BATCH_ROWS,
        "the replay ended at the first batch"
    );
}

/// A write, an `EXPLAIN` and a catalog command keep the materialized path:
/// the consumer still sees columns then batches, and the statement's
/// effects and plan land exactly as `query`'s.
#[test]
fn writes_explain_and_catalog_commands_replay_through_the_consumer() {
    let mut c = common::fixtures::connection();

    // A write with a RETURN: the rows replay after the run; the write
    // applied exactly as `query`'s.
    let (columns, rows, summary) = collect(&mut c, "CREATE (:W {i: 1}) RETURN 1 AS one");
    assert_eq!(columns, ["one"]);
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    assert_eq!(summary.stats.nodes_created, 1);
    assert!(summary.bookmark.is_some(), "the write committed");
    let stored = common::rows::run(&mut c, "MATCH (w:W) RETURN w.i AS i");
    assert_eq!(stored.rows, vec![vec![Value::Int(1)]]);

    // EXPLAIN produces no rows and carries the plan, as `query`'s does.
    let expected = common::rows::run(&mut c, "EXPLAIN MATCH (n:W) RETURN n");
    let (columns, rows, summary) = collect(&mut c, "EXPLAIN MATCH (n:W) RETURN n");
    assert_eq!(columns, expected.header.columns);
    assert!(rows.is_empty());
    assert!(summary.plan.is_some());

    // A catalog command: same rows as `query`.
    common::rows::run(&mut c, "CREATE INDEX w_i FOR (w:W) ON (w.i)");
    let expected = common::rows::run(&mut c, "SHOW INDEXES");
    let (columns, rows, _) = collect(&mut c, "SHOW INDEXES");
    assert_eq!(columns, expected.header.columns);
    assert_eq!(rows, expected.rows);
}

/// ADR-0691: a streamed cell whose expanded size is over the expression cap
/// is refused before its batch reaches the consumer, like the materialized
/// result — shared payloads are small in memory and exponential once walked.
#[test]
fn a_streamed_cell_over_the_expansion_cap_is_refused_before_delivery() {
    let mut c = common::fixtures::workspace_capped(BUDGET);
    let mut batches = 0usize;
    let err = c
        .query_streaming(
            "UNWIND range(1, 3) AS i \
             RETURN reduce(acc = [1], x IN range(1, 60) | [acc, acc]) AS v",
            Default::default(),
            CancelToken::new(),
            |event| {
                if let StreamEvent::Batch(_) = event {
                    batches += 1;
                }
                Ok(BatchFlow::Continue)
            },
        )
        .expect_err("a 2^60-leaf cell must be refused");
    assert!(
        matches!(
            err,
            relate::Error::Capacity {
                kind: relate::CapacityKind::Expression,
                ..
            }
        ),
        "typed expression-capacity refusal, got {err:?}"
    );
    assert_eq!(batches, 0, "no batch may carry the refused cell");
}

/// A row outside the page is never projected, as on the materialized
/// terminal: the error a skipped or cut row would raise (`10 / 0`) does not
/// fail an answer the page does not contain.
#[test]
fn a_row_outside_the_page_is_never_evaluated() {
    let mut c = common::fixtures::connection();
    for statement in [
        "UNWIND [1, 2, 0] AS i RETURN 10 / i AS q LIMIT 2",
        "UNWIND [0, 1, 2] AS i RETURN 10 / i AS q SKIP 1",
        "UNWIND [0, 1, 0] AS i RETURN 10 / i AS q SKIP 1 LIMIT 1",
    ] {
        let expected = common::rows::run(&mut c, statement);
        let (columns, rows, _) = collect(&mut c, statement);
        assert_eq!(columns, expected.header.columns, "{statement}");
        assert_eq!(rows, expected.rows, "{statement}");
    }
}

/// ADR-1055 memory proof: a `MATCH` expansion feeding the terminal `RETURN`
/// pushes its rows into the consumer as the walk produces them, so the
/// walk's peak workspace is one batch whatever the row count — with and
/// without a `LIMIT` (whose cap collected its page before). The collected
/// form holds every row of the answer.
#[test]
fn a_match_expansion_streams_with_a_peak_of_one_batch() {
    let mut c = common::fixtures::workspace_capped(BUDGET);
    common::rows::run(&mut c, "UNWIND range(1, 2000) AS i CREATE (:N {i: i})");
    for batch in 0..10 {
        let (from, to) = (batch * 10_000 + 1, (batch + 1) * 10_000);
        common::rows::run(
            &mut c,
            &format!(
                "UNWIND range({from}, {to}) AS x \
                 MATCH (a:N {{i: x % 2000 + 1}}), (b:N {{i: (x * 7) % 2000 + 1}}) \
                 CREATE (a)-[:R {{w: x}}]->(b)"
            ),
        );
    }
    for (statement, expected) in [
        (
            "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b, r.w AS w",
            100_000,
        ),
        (
            "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b, r.w AS w LIMIT 90000",
            90_000,
        ),
        (
            "MATCH (a:N)-[r:R]->(b:N) RETURN a.i AS a, b.i AS b, r.w AS w SKIP 5 LIMIT 90000",
            90_000,
        ),
    ] {
        let (mut seen, mut batches) = (0usize, 0usize);
        let summary = c
            .query_streaming(statement, Default::default(), CancelToken::new(), |event| {
                if let StreamEvent::Batch(batch) = event {
                    batches += 1;
                    seen += batch.len();
                }
                Ok(BatchFlow::Continue)
            })
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
        assert_eq!(seen, expected, "{statement}");
        assert!(batches > 50, "{statement}: bounded batches, got {batches}");
        assert!(summary.rows.is_empty(), "{statement}");
        assert_eq!(summary.header.columns, ["a", "b", "w"], "{statement}");
        let peak = summary
            .receipt
            .as_ref()
            .expect("admission receipt present")
            .peak_logical_bytes;
        assert!(
            peak < 2 << 20,
            "{statement}: the walk's peak workspace is one batch, got {peak} bytes"
        );
    }
}
