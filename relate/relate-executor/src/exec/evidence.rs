//! One clause's read-and-write evidence (ADR-0793, ADR-0748): the
//! [`ClauseEvidence`] facts and the one [`clause_evidence`] walk that
//! folds them, shared by the eager clause boundary's reader predicate
//! and the `IN TRANSACTIONS` parity admission.

use relate_ir::{walk_clauses, Clause};
use relate_planner::{clause_reads_graph, ClauseReadsGraph};

use super::mutates_store;

/// One clause's read-and-write evidence — the facts both the eager
/// clause boundary's reader predicate (ADR-0793) and the `IN
/// TRANSACTIONS` parity admission (ADR-0748) ask about a clause:
/// whether the clause itself reads the graph (the planner's per-clause
/// verdict, a `MATCH` or a `MERGE`'s pattern), whether a procedure call
/// inside it leaves its reads — and, unregistered, its writes —
/// unknown, whether a graph-reading *expression* inside it reads, and
/// whether it writes the store. The two read facts are kept apart
/// because they are not one fact: their consumers ask different
/// questions (the eager boundary asks whether any read happens; the
/// parity admission asks which kind, a clause-verdict read being
/// coincident with a same-slot write where a graph-reading expression
/// never is).
#[derive(Default)]
pub(crate) struct ClauseEvidence {
    /// A clause-verdict read (the planner's `Reads` arm).
    pub(crate) reads: bool,
    /// A procedure call whose reads the IR cannot name (the `Opaque`
    /// arm — an unregistered procedure's writes are not knowable
    /// either).
    pub(crate) opaque: bool,
    /// A graph-reading expression anywhere inside the clause.
    pub(crate) expr_reads: bool,
    /// A store write ([`mutates_store`], `LOAD CSV` excluded).
    pub(crate) writes: bool,
}

impl ClauseEvidence {
    /// Whether any graph read happens — the eager clause boundary's
    /// question (ADR-0793), all three read facts at once.
    pub(crate) fn reads_graph(&self) -> bool {
        self.reads || self.opaque || self.expr_reads
    }
}

/// One clause's [`ClauseEvidence`], folded in a single
/// [`walk_clauses`](relate_ir::walk_clauses) pass over the clause and
/// everything nested inside it (`CALL { … }` bodies, `WHEN`/`ELSE`
/// branches, `FOREACH` bodies, expression subqueries): the planner's
/// per-clause read verdict
/// ([`clause_reads_graph`](relate_planner::clause_reads_graph)), the
/// expression walk's [`Expr::reads_graph`](relate_ir::Expr::reads_graph),
/// and this layer's [`mutates_store`] — so no consumer of the three
/// facts walks the vocabulary a second time. The pinned vocabulary,
/// never a second clause table: a new clause variant fails compilation
/// in the canonical match, not silently here.
pub(crate) fn clause_evidence(clause: &Clause) -> ClauseEvidence {
    let mut evidence = ClauseEvidence::default();
    walk_clauses(
        std::slice::from_ref(clause),
        &mut |clause| {
            match clause_reads_graph(clause) {
                ClauseReadsGraph::Reads => evidence.reads = true,
                ClauseReadsGraph::Opaque => evidence.opaque = true,
                ClauseReadsGraph::DoesNotRead => {}
            }
            evidence.writes |= mutates_store(clause);
        },
        &mut |expr| evidence.expr_reads |= expr.reads_graph(),
        &mut |_| {},
    );
    evidence
}
