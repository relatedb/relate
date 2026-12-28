//! The `CALL { … } IN TRANSACTIONS` body's row-production strategy
//! (ADR-0669, narrowed by ADR-0748 and ADR-1066): the statement-level
//! admission [`batch_pass_admission`] and the two producers it chooses
//! between — the batch pass ([`pass_batch_rows`], one clause-engine
//! crossing over the whole batch) and the per-row path
//! ([`per_row_batch_rows`]). Split out of `in_transactions.rs`, which
//! keeps the arm's streaming loop, its charging invariant, the option
//! resolution and the error/status rendering.

use std::collections::BTreeMap;
use std::collections::HashSet;

use relate_core::{Result, Value};
use relate_ir::{Clause, Query};
use relate_names::SmallName;

use super::super::seeded_body::execute_query_seeded;
use super::{row_product, scope_seed, BodySeed, SubquerySpec};
use crate::ctx::QueryCtx;
use crate::exec::call::in_tx_batch::ChargedRows;
use crate::exec::evidence::{clause_evidence, ClauseEvidence, PropLocation};
use crate::exec::row_production::body_projects_rows;
use crate::overlay::ExecGraph;
use crate::row::Row;

/// Whether an `IN TRANSACTIONS` body takes the batch pass (ADR-0669,
/// narrowed by ADR-0748 and ADR-1066): one clause-engine invocation and
/// one nested-budget tick per batch, the body's clause list running over
/// the batch's seed rows exactly as it would in a plain statement —
/// the per-row statement-engine loop never entered. The batch commits
/// per batch either way (ADR-0210); what the pass removes is the
/// per-row invocation, which is pure overhead — the caller already
/// named the batch.
///
/// The exclusions are named predicates beside this function, each
/// carrying its own reason and traversal: a multi-stage body
/// ([`Query::is_single_flat_part`]) and a projecting body
/// ([`body_projects_rows`], the canonical trailing-clause table — a
/// terminal `LOAD CSV` projects and stays per-row with it) have no
/// one-pass shape; a `WITH`-carrying body ([`body_carries_with`]) and
/// a DDL body ([`body_has_ddl`]) are per-row by construction; a body
/// whose graph reads and writes sit at different clause slots, whose
/// later clauses read properties its earlier clauses write, or
/// carrying a procedure call
/// ([`clauses_need_per_row_interleaving`], ADR-0748, ADR-1066), runs
/// per row for Neo4j parity — its executions observe the earlier
/// executions' writes within a batch, and only those.
pub fn batch_pass_admission(query: &Query) -> bool {
    query.is_single_flat_part()
        && !body_projects_rows(query)
        && !body_carries_with(query)
        && !body_has_ddl(query)
        // The flat part is established by the first conjunct; the
        // parity leg reads exactly its clause slice.
        && !clauses_need_per_row_interleaving(&query.parts[0].clauses)
}

/// The structural exclusion (ADR-0669): a `WITH`-carrying body needs
/// the importing-scope re-attach (`run_nested_clauses`), which
/// re-attaches one scope row per nested invocation — per-row by
/// construction (the legacy importing-`WITH` form keeps the per-row
/// path with it).
///
/// Read over the body's **own** clauses only — [`query_any_clause`]'s
/// part-level walk, no nested-body descent — because a `WITH` inside a
/// nested body re-attaches scope inside that body's own per-row
/// driver, so it excludes nothing here. The parity fold below
/// ([`clauses_need_per_row_interleaving`]) is the counterpoint: it
/// descends, because nested bodies carry real reads and writes.
fn body_carries_with(query: &Query) -> bool {
    relate_planner::query_any_clause(query, &mut relate_planner::clause_is_with)
}

/// The structural exclusion (ADR-0669): schema/admin DDL has no
/// per-row work to batch — same part-level walk as
/// [`body_carries_with`], same own-clauses-only scope.
fn body_has_ddl(query: &Query) -> bool {
    relate_planner::query_any_clause(query, &mut relate_planner::clause_is_ddl_command)
}

/// The span of clause slots one kind of parity evidence covers
/// (ADR-0748): absent, at one slot, or spread over more.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EvidenceSpan {
    Absent,
    At(usize),
    Spread,
}

impl EvidenceSpan {
    /// Observe evidence at `slot`: absent becomes at-slot, at-slot
    /// stays while the same slot repeats, any different slot spreads.
    fn observe(&mut self, slot: usize) {
        *self = match *self {
            Self::Absent => Self::At(slot),
            Self::At(at) if at == slot => *self,
            _ => Self::Spread,
        };
    }
}

/// The parity exclusion (ADR-0748, widened to property evidence by
/// ADR-1066 and entity-deletion evidence by ADR-1067): some clause
/// position of the body reads the graph while a *different* clause
/// position writes it — the pass runs clause *k* for every row of the
/// batch before clause *k+1* starts, where Neo4j's nested loop finishes
/// each row's whole body first, so a read and a write at different
/// positions observe different states (a read before the write misses
/// the earlier rows' writes; a read after it sees the later rows' too)
/// — a later clause reads a *property* an earlier clause writes (two
/// `SET` clauses: `SET g.v = …` then `SET g.w = toString(g.v)`, where
/// the pass let every row's second `SET` read the whole batch's final
/// `v`) — a clause position touches a *variable* another position
/// deletes (a `CREATE` of a relationship from it, a label write on it,
/// a read of its properties: on the pass row 2's touch runs before row
/// 1's delete or after every row's, where Neo4j's row 2 runs after row
/// 1's delete and fails to load the entity, ADR-1067) — or the body
/// carries a procedure call, whose reads are not knowable from the IR.
/// One leg of the admission, not the whole per-row decision: a
/// `WITH`-carrying, projecting or DDL body runs per row by the other
/// exclusions.
///
/// The input is exactly the shape it reads — the flat part's clause
/// slice, its slots the loop positions — and each clause's evidence is
/// the shared [`clause_evidence`] walk's:
/// everything a nested body inside it
/// contributes (a `CALL { … }` body, a `WHEN` branch, a `FOREACH`
/// list, an expression subquery) evaluates inside its host's slot, so
/// its evidence lands there — a nested body mixing reads and writes is
/// internally per-row and never excludes the outer body by itself.
/// The walk folds once; the two named rules below each judge the fold
/// with their own model — the graph-structure rule its clause-slot
/// spans, the property rule its prefix of written locations.
///
/// A clause-verdict read and a write at the SAME slot are coincident —
/// the operator matches its pattern per row on both paths (ADR-0669's
/// within-clause rule, pinned by its `MERGE` tests) — which is what
/// keeps a lone `MERGE` (its pattern read and its create write in one
/// clause) on the pass. A graph-reading **expression** is never
/// coincident with a write, not even the write in its own clause: the
/// batch crossing evaluates a clause's expressions for every row of
/// the batch before its writes land, so a lone write clause carrying a
/// pattern comprehension interleaves too (measured: a lone `CREATE`
/// whose property map holds a pattern comprehension answers `[0, 0]`
/// on the pass where Neo4j answers `[0, 1]`). A **property** read on a
/// bound variable is back to coincident at its own slot — the
/// mutating operator evaluates its expressions per row (measured,
/// ADR-1066: a lone `SET g.v = coalesce(g.v, 0) + i` accumulates
/// identically on both paths) — but never beside a write of the same
/// location at another slot, in either direction.
///
/// Read evidence: a `MATCH` or `MERGE` clause (the planner's per-clause
/// verdict [`clause_reads_graph`](relate_planner::clause_reads_graph),
/// its `Opaque` arm the procedure case), a graph-reading expression
/// ([`Expr::reads_graph`](relate_ir::Expr::reads_graph), the one home
/// of that shape list — its evidence lands on its hosting clause's
/// slot), or a property read on a bound variable
/// ([`PropEvidence::reads`](crate::exec::evidence::PropEvidence),
/// ADR-1066). Write evidence: the executor's one per-clause mutation
/// answer ([`mutates_store`](crate::exec::mutates_store): the
/// planner's clause table plus the procedure registry's writes flag),
/// which never counts `LOAD CSV` (a file read), and the property
/// writes ([`PropEvidence::writes`](crate::exec::evidence::PropEvidence),
/// ADR-1066).
fn clauses_need_per_row_interleaving(clauses: &[Clause]) -> bool {
    let evidence: Vec<ClauseEvidence> = clauses.iter().map(clause_evidence).collect();
    graph_reads_and_writes_span_slots(&evidence)
        || a_property_read_and_its_write_span_slots(&evidence)
        || a_delete_and_its_raising_touch_span_slots(&evidence)
}

/// ADR-0748's rule over the fold: a graph read and a graph write at
/// different clause slots, or any procedure call — the structural
/// divergence class. Same-slot read-and-write is coincident
/// (ADR-0669's within-clause rule); a graph-reading expression never
/// is, so it spreads the read span outright.
fn graph_reads_and_writes_span_slots(evidence: &[ClauseEvidence]) -> bool {
    let mut reads = EvidenceSpan::Absent;
    let mut writes = EvidenceSpan::Absent;
    for (slot, evidence) in evidence.iter().enumerate() {
        // A procedure call decides the rule on its own — its reads are
        // not knowable from the IR, and an unregistered procedure's
        // writes are not either, so nothing later in the body can make
        // it coincident (ADR-0748's outright rule).
        if evidence.opaque {
            return true;
        }
        if evidence.reads {
            reads.observe(slot);
        }
        // A graph-reading expression never coincides with a write, not
        // even the write in its own clause: the batch crossing
        // evaluates the clause's expressions for every row before its
        // writes land, so its evidence spreads — a lone write clause
        // with a pattern comprehension interleaves too (the doc's
        // measured record).
        if evidence.expr_reads {
            reads = EvidenceSpan::Spread;
        }
        if evidence.writes {
            writes.observe(slot);
        }
    }
    match (reads, writes) {
        // No reads or no writes at all: nothing to interleave.
        (EvidenceSpan::Absent, _) | (_, EvidenceSpan::Absent) => false,
        // Every read and every write at one same slot: coincident
        // (ADR-0669's within-clause rule) — the pass keeps the body.
        (at @ EvidenceSpan::At(_), span) if at == span => false,
        // A read and a write at different slots: interleave (ADR-0748).
        _ => true,
    }
}

/// ADR-1066's rule over the fold: a read and a write of one property
/// location at **different** clause slots, in either direction — a
/// later slot reading a location an earlier slot wrote (the pass lets
/// the read observe every row's write, later rows' included, where
/// Neo4j's nested loop gives it the earlier rows' and its own only —
/// the measured two-`SET` divergence), or a later slot writing a
/// location an earlier slot read (the pass lets the earlier read miss
/// every row's write, where Neo4j's row *j* sees rows < *j*'s). Each
/// slot is checked against the prefix of earlier slots' reads and
/// writes, never its own: same-slot read-and-write is the
/// within-clause rule's coincident case.
fn a_property_read_and_its_write_span_slots(evidence: &[ClauseEvidence]) -> bool {
    let mut reads_so_far: HashSet<PropLocation> = HashSet::new();
    let mut writes_so_far: HashSet<PropLocation> = HashSet::new();
    for clause in evidence {
        if observes_any(&clause.props.reads, &writes_so_far)
            || observes_any(&reads_so_far, &clause.props.writes)
        {
            return true;
        }
        reads_so_far.extend(clause.props.reads.iter().cloned());
        writes_so_far.extend(clause.props.writes.iter().cloned());
    }
    false
}

/// ADR-1067's rule over the fold: a delete of a variable at **one**
/// clause slot and a raising touch of that variable at **another** —
/// in either direction. A raising touch is a touch that must load the
/// variable's entity: a property read of it (any key — the ADR-1066
/// walk's read half, `SET n.name = n.name`'s right-hand side, a
/// whole-node read) or a hard write on it (the vocabulary
/// `EntityEvidence::hard_writes` names: a label item's target, a
/// `CREATE` pattern's named node positions). On the pass, the touch at the
/// earlier slot runs for every row before any row's delete (row 2's
/// `CREATE` builds on a node row 1 has not deleted yet), and the touch
/// at the later slot runs for every row after every row's delete (row
/// 1's touch sees row 2's delete too) — where Neo4j's nested loop runs
/// row *j*'s touch between rows *j−1*'s and *j*'s deletes and fails to
/// load the entity. A property *write* is not a raising touch: the
/// measured control (a constant `SET` beside a delete, one batch)
/// answers the same on both paths, a same-batch-deleted property write
/// being the lenient no-op both engines keep. Each slot is checked
/// against the prefix of earlier slots, never its own: same-slot
/// delete-and-touch is the within-clause rule's coincident case (a
/// nested body's evidence lands on its host's slot and evaluates
/// inside the host's per-row pass).
fn a_delete_and_its_raising_touch_span_slots(evidence: &[ClauseEvidence]) -> bool {
    let mut deletes_so_far: HashSet<&SmallName> = HashSet::new();
    let mut touches_so_far: HashSet<&SmallName> = HashSet::new();
    for clause in evidence {
        if touches_cross(clause, &deletes_so_far) || deletes_cross(clause, &touches_so_far) {
            return true;
        }
        deletes_so_far.extend(clause.entity.deletes.iter());
        touches_so_far.extend(clause.raising_touches());
    }
    false
}

/// Whether this clause's raising touches name any variable an earlier
/// slot deletes — the touch-after-delete direction.
fn touches_cross(clause: &ClauseEvidence, deletes: &HashSet<&SmallName>) -> bool {
    clause.raising_touches().any(|var| deletes.contains(&var))
}

/// Whether this clause's deletes name any variable an earlier slot
/// raises a touch on — the delete-after-touch direction.
fn deletes_cross(clause: &ClauseEvidence, touches: &HashSet<&SmallName>) -> bool {
    clause
        .entity
        .deletes
        .iter()
        .any(|var| touches.contains(var))
}

/// Whether any location in `reads` observes any location in `writes`
/// (ADR-1066) — the one directional scan the slot rule runs twice,
/// once per direction.
fn observes_any(reads: &HashSet<PropLocation>, writes: &HashSet<PropLocation>) -> bool {
    reads
        .iter()
        .any(|read| writes.iter().any(|write| read.observes(write)))
}

/// The batch pass (ADR-0669): the whole batch's scope seeds — the same
/// per-row [`scope_seed`] policy — in one [`execute_query_seeded`]
/// crossing, the batch's one nested-budget tick. A non-projecting
/// body's pass-through is the outer rows (the batch twin of the
/// per-row path's `outer.clone()`), so the crossing's own output is
/// discarded. Rollback stays with the caller's per-batch snapshot.
pub(super) fn pass_batch_rows(
    graph: &ExecGraph<'_>,
    batch: &[Row],
    spec: &SubquerySpec<'_>,
    params: &BTreeMap<String, Value>,
    qctx: QueryCtx<'_>,
    out: &mut ChargedRows,
) -> Result<()> {
    let mut seeds = ChargedRows::from_rows(
        batch
            .iter()
            .map(|row| scope_seed(graph, spec, row).map(BodySeed::into_row))
            .collect::<Result<Vec<_>>>()?,
    )?;
    // The seeds are a second copy of the batch, live for the crossing's
    // lifetime: `seeds`'s own charge keeps them billed (it drops with the
    // struct) while the body runs, so the ledger sees both copies. The
    // crossing's own output is discarded — a non-projecting body's
    // pass-through is the outer rows below.
    execute_query_seeded(graph, spec.query, params, seeds.take_rows(), qctx)?;
    out.extend(batch.iter().cloned())
}

/// The per-row path, for the bodies the pass cannot take (a
/// `WITH`-carrying body, a projecting body, schema/admin DDL) and,
/// since ADR-0748, every body whose graph reads and writes sit at
/// different clause positions, and every body carrying a procedure
/// call — and, since ADR-1066, every body whose later clauses read
/// properties its earlier clauses write — the shapes whose executions
/// must observe the earlier executions' writes within a batch: one
/// nested statement-engine invocation per row through
/// [`row_product`], the `OPTIONAL CALL` empty-body pad included.
pub(super) fn per_row_batch_rows(
    graph: &ExecGraph<'_>,
    batch: &[Row],
    spec: &SubquerySpec<'_>,
    params: &BTreeMap<String, Value>,
    qctx: QueryCtx<'_>,
    out: &mut ChargedRows,
) -> Result<()> {
    for row in batch {
        out.extend(row_product(graph, row, spec, params, qctx)?)?;
    }
    Ok(())
}
