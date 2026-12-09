//! The inter-clause handoff vocabulary: the guards that decide how one
//! clause's output reaches the next — a projection follower parks the
//! generator, a write crosses the barrier, the eager clause boundary
//! (ADR-0793) drains pending writes first — and the epilogues that hand
//! a produced stream's PROFILE facts to its consumer.

use relate_core::Result;
use relate_ir::Clause;

use crate::metrics::ParkedRecord;
use crate::row::Row;

use super::super::classification::ProjectionFields;
use super::super::evidence::clause_evidence;
use super::super::feed::{RowStream, StreamedFeed};
use super::super::profile_tick::ProfileTick;

/// Whether the clause after a generator is the `WITH`/`RETURN` that consumes
/// its feed (ADR-0660): every projection takes a generated feed, deciding
/// fold against collect from its own resolved bounds, so the dispatcher
/// reads only whether a projection follows — never which shape folds. The
/// one predicate every generator arm (`UNWIND`, `LOAD CSV`, `CALL { … }`)
/// parks by.
pub(super) fn projection_follows(next: Option<&Clause>) -> bool {
    next.and_then(ProjectionFields::from_clause).is_some()
}

/// The eager clause boundary's reader predicate (ADR-0793): whether
/// dispatching `clause` reads graph state its predecessor clauses wrote —
/// any of the three read facts the shared evidence walk
/// ([`clause_evidence`]) folds: the clause's own verdict in the
/// canonical planner table (a `MATCH`, a `MERGE`'s pattern, and the
/// procedure `Opaque` whose reads are not knowable from the IR), a
/// nested body's verdict (`CALL { … }` bodies, `WHEN`/`ELSE` branches,
/// `FOREACH` bodies and expression subqueries — the walk descends them
/// all), or any graph-reading expression (a pattern predicate, a
/// `shortestPath`, an `EXISTS`/`COUNT`/`COLLECT` subquery). The write
/// fact the walk also folds is not this predicate's question.
fn is_graph_reader(clause: &Clause) -> bool {
    clause_evidence(clause).reads_graph()
}

/// The eager clause boundary (ADR-0793): a clause that reads the graph never
/// runs while its input stream still carries pending writes. The write
/// barrier emits each batch lazily, so a reader dispatched over it observes
/// only the batches pulled so far and diverges from the statement's serial
/// semantics — a `CREATE`-then-`MERGE` creates a second node for a key whose
/// batch has not landed. Draining the stream first lands every remaining
/// write batch (the drained rows one retained container charged per
/// ADR-0463), so every clause sees the fully-written graph of all preceding
/// clauses. A reader over a stream with no pending writes keeps streaming:
/// the hold is paid only when writes actually pend, so the ADR-0555/0660
/// streaming shapes (an `UNWIND` feed into `MERGE`) are unchanged.
pub(super) fn drain_across_boundary<'a>(
    mut stream: RowStream<'a>,
    clause: &Clause,
) -> Result<RowStream<'a>> {
    if stream.has_pending_writes() && is_graph_reader(clause) {
        Ok(RowStream::held(stream.drain()?))
    } else {
        Ok(stream)
    }
}

/// The `CALL { … }` product's park admission — [`projection_follows`],
/// plus this clause's own fact: a body that writes the store never parks,
/// whatever its consumer. The writes fact is the shared evidence walk's
/// ([`clause_evidence`]: any store-mutating clause anywhere in the body,
/// nested bodies included — one walk, never a second fold beside it).
/// The parked form runs the body lazily, one outer row at a time, so a
/// writing body's writes would interleave with the consuming projection's
/// per-row graph reads (a `COUNT { MATCH … }` item would see the writes
/// of the rows pulled so far, not all of them); the materializing form
/// runs every body before any projection row is evaluated. A writing
/// body's semantics therefore never depend on when the consuming
/// projection evaluates its items.
pub(super) fn call_product_parks(next: Option<&Clause>, clause: &Clause) -> bool {
    projection_follows(next) && !clause_evidence(clause).writes
}

/// Park a clause's generator in the loop's one stream slot for the
/// projection that follows, and close its tick — the one epilogue every
/// parking arm (LOAD CSV, UNWIND, CALL) runs: no arm ran, the consumer's
/// own tick covers the work, and the parked clause reports its facts when
/// that tick closes (the taken tick is what keeps the shared tail from
/// recording it again).
pub(super) fn park_and_defer<'a>(
    feed: StreamedFeed<'a>,
    record: Option<ParkedRecord<'a>>,
    metrics_tick: &mut Option<ProfileTick<'a>>,
) -> RowStream<'a> {
    defer_produced(RowStream::profiled(feed, record), metrics_tick)
}

/// The write family's counterpart to the parking form: a write clause's
/// rows cross the write barrier (ADR-0660's `pass` disposition — one batch
/// written as it arrives, its rows handed to the consumer as the barrier's
/// own stream), and the produced stream defers its PROFILE facts like
/// every produced form. The one spelling of the two-layer handoff the
/// write arms share.
pub(super) fn write_and_defer<'a>(
    stream: RowStream<'a>,
    record: Option<ParkedRecord<'a>>,
    write: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'a,
    metrics_tick: &mut Option<ProfileTick<'a>>,
) -> Result<RowStream<'a>> {
    Ok(defer_produced(
        stream.write_barrier(write, record)?,
        metrics_tick,
    ))
}

/// The produced-stream epilogue: a stream that carries its own PROFILE
/// facts reports the clause when its consumer drains or stops it, so the
/// arm hands over its tick and the shared tail never records the empty
/// probe. The one spelling of the deferral, beside the parking form.
pub(super) fn defer_produced<'a>(
    stream: RowStream<'a>,
    metrics_tick: &mut Option<ProfileTick<'a>>,
) -> RowStream<'a> {
    drop(metrics_tick.take());
    stream
}
