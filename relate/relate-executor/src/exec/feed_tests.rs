//! The batch stream's and the generator spine's unit tests, a child of
//! `feed.rs` so they keep its private items in scope.

use super::*;
use crate::exec::test_support::batches_ledger;
use crate::test_support::assert_pool_refusal;

#[test]
fn batches_are_bounded_by_batch_rows() {
    let rows = (0..=BATCH_ROWS).map(|_| Row::new()).collect();
    let mut stream = RowStream::held(rows);
    let first = stream
        .next_batch()
        .expect("the held stream is infallible")
        .expect("a first batch");
    assert_eq!(first.into_iter().count(), BATCH_ROWS);
    let tail = stream
        .next_batch()
        .expect("the held stream is infallible")
        .expect("a tail batch");
    assert_eq!(tail.into_iter().count(), 1);
    assert!(stream
        .next_batch()
        .expect("the held stream is infallible")
        .is_none());
}

/// ADR-0660's write barrier: a write over an input longer than one
/// batch is handed one bounded batch at a time — never the whole
/// input — and its transformed rows are emitted as the stream's own
/// rows, one batch in flight on the ledger.
#[test]
fn the_write_barrier_holds_one_batch_not_the_whole_input() {
    let batches = 4;
    let rows: Vec<Row> = (0..batches * BATCH_ROWS).map(|_| Row::new()).collect();
    let mut ledger = crate::test_support::roomy_ledger();
    let guard = relate_core::tokens::LedgerGuard::install(&mut ledger);
    let stream = RowStream::held(rows);
    let mut widths = Vec::new();
    let mut out = stream
        .write_barrier(
            |batch| {
                widths.push(batch.len());
                Ok(batch)
            },
            None,
        )
        .expect("the held stream is infallible");
    let mut emitted = 0usize;
    while let Some(batch) = out.next_batch().expect("the held stream is infallible") {
        emitted += batch.into_vec().len();
    }
    drop(out);
    assert_eq!(widths, vec![BATCH_ROWS; batches]);
    assert_eq!(emitted, batches * BATCH_ROWS);
    let one_batch = crate::workspace::retained_rows_bytes(BATCH_ROWS, 0);
    let (_, peak, _) = relate_core::tokens::workspace_meter().expect("a ledger is installed");
    // The input batch is in flight while the write runs; the emitted
    // batch is the stream's one row container. Both are one batch —
    // never the whole input beside the whole answer.
    assert!(
        peak <= 2 * one_batch,
        "the barrier billed {peak} bytes, more than one batch in flight plus one emitted"
    );
    drop(guard);
}

/// The write's transformed output streams: a write over more answer
/// than the pool holds answers under it, because only one batch is ever
/// in flight — the collected form is what refuses (the sibling
/// `materialize` pin).
#[test]
fn the_write_barrier_streams_an_answer_past_the_pool() {
    let mut ledger = batches_ledger(3, 0);
    let guard = relate_core::tokens::LedgerGuard::install(&mut ledger);
    let rows: Vec<Row> = (0..4 * BATCH_ROWS).map(|_| Row::new()).collect();
    let mut stream = RowStream::held(rows)
        .write_barrier(Ok, None)
        .expect("the held stream is infallible");
    let mut emitted = 0usize;
    while let Some(batch) = stream
        .next_batch()
        .expect("a streamed answer never crosses the pool")
    {
        emitted += batch.into_vec().len();
    }
    assert_eq!(emitted, 4 * BATCH_ROWS);
    drop(guard);
}

/// A produced sequence materializes through the charged batch loop:
/// the collecting consumer's container refuses at the crossing batch,
/// never after the whole result is already in hand.
#[test]
fn materialize_refuses_a_produced_answer_past_the_pool() {
    let mut ledger = batches_ledger(3, 0);
    let guard = relate_core::tokens::LedgerGuard::install(&mut ledger);
    let rows = (0..4 * BATCH_ROWS).map(|_| Ok::<Row, relate_core::Error>(Row::new()));
    assert_pool_refusal(
        RowStream::emitting(rows)
            .materialize()
            .expect_err("an answer past the pool must refuse"),
    );
    drop(guard);
}

#[test]
fn stop_generates_nothing_further() {
    let mut stream = RowStream::held(vec![Row::new()]);
    stream.stop().expect("the held stream is infallible");
    assert!(stream
        .next_batch()
        .expect("the held stream is infallible")
        .is_none());
    assert!(stream
        .drain()
        .expect("the held stream is infallible")
        .is_empty());
}

/// A completing source runs out its remaining work when the consumer
/// stops (ADR-0660: a page stops the rows, not the transactions); the
/// rows past the page are discarded, never emitted.
#[test]
fn a_stop_finishes_a_completing_source() {
    let pulls = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&pulls);
    let rows = (0..3 * BATCH_ROWS).map(move |_| {
        counter.set(counter.get() + 1);
        Ok(Row::new())
    });
    let mut stream = RowStream::emitting_to_completion(rows, None);
    assert_eq!(
        stream
            .next_batch()
            .expect("the produced stream is infallible")
            .expect("a first batch")
            .into_iter()
            .count(),
        BATCH_ROWS
    );
    stream.stop().expect("the produced stream is infallible");
    assert_eq!(
        pulls.get(),
        3 * BATCH_ROWS,
        "every remaining row was pulled"
    );
    assert!(stream
        .next_batch()
        .expect("the stopped stream yields nothing")
        .is_none());
}

/// A produced source batches exactly like a held one: the same batch
/// bound, the same exhaustion, and no rows in hand to probe.
#[test]
fn a_produced_source_batches_like_a_held_one() {
    assert!(RowStream::emitting(std::iter::empty()).probe().is_empty());
    let mut stream =
        RowStream::emitting((0..=BATCH_ROWS).map(|_| Ok::<Row, relate_core::Error>(Row::new())));
    let first = stream
        .next_batch()
        .expect("the produced stream is infallible")
        .expect("a first batch");
    assert_eq!(first.into_iter().count(), BATCH_ROWS);
    assert_eq!(
        stream
            .next_batch()
            .expect("the produced stream is infallible")
            .expect("a tail batch")
            .into_iter()
            .count(),
        1
    );
    assert!(stream
        .next_batch()
        .expect("the produced stream is infallible")
        .is_none());
}

/// A producer's error ends the stream at the pull that produced it; a
/// batch already delivered is not retracted.
#[test]
fn a_producer_error_ends_the_stream() {
    let rows: Vec<Result<Row>> = (0..=BATCH_ROWS)
        .map(|_| Ok(Row::new()))
        .chain([Err(relate_core::Error::internal("boom"))])
        .collect();
    let mut stream = RowStream::emitting(rows.into_iter());
    assert_eq!(
        stream
            .next_batch()
            .expect("the first batch is fine")
            .expect("a batch")
            .into_iter()
            .count(),
        BATCH_ROWS
    );
    assert!(stream.next_batch().is_err());
    assert!(stream
        .next_batch()
        .expect("the ended stream yields nothing")
        .is_none());
}
