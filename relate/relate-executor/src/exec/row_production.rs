//! The row-production classification — whether a concluding clause,
//! part or body projects statement rows of its own. The query-structure
//! levels — the FINAL-stage cursor, the any-arm fold, the
//! concluding-clause hand-off — are the one shared body-descent
//! skeleton in the IR (ADR-0740: `relate_ir::stage_projects_rows`,
//! `Query::final_stage_projects_rows`), into which this layer injects
//! its concluding-clause verdict ([`spills_concluding`]); this module
//! keeps that verdict, the stage/body entries its consumers read, and
//! the NEXT-seeding vocabulary ([`unit_output_concluding`] /
//! [`parts_have_unit_output`]), split out of the statement-driver root so
//! the classification lives beside its own vocabulary instead of inside
//! the drivers. The conditional's branch-set model is its own sibling
//! ([`super::conditional_branches`]); this verdict consumes it
//! downward.

use relate_ir::{stage_concluding_clauses, Clause, Query, SingleQuery};
use relate_planner::clause_projects_rows;

use super::conditional_branches::ConditionalBranches;

/// Whether a `CALL { … }` / `WHEN` body projects a statement result of
/// its own — its FINAL stage's arms, through the one shared
/// body-descent skeleton (ADR-0740) under this layer's
/// [`spills_concluding`] verdict; a body that is itself a NEXT chain is
/// judged by its final stage, never its first, the exact wrong-cursor
/// drop fixed before the skeleton had one home. Read by every
/// body-level consumer: the CALL-subquery driver's merge policy
/// (`call::call_subquery_row`), the conditional driver's per-row branch
/// read (`call::conditional::exec_conditional`), the batch-pass
/// admission (`call::in_tx_strategy::batch_pass_admission`) and
/// [`spills_concluding`]'s own nested-body descent — this layer's
/// descent under the shared skeleton, where the naming layer's
/// (`relate_ir::Query::projects_columns`) is the twin verdict over the
/// same structure walk; the agreement test beside this module pins the
/// two verdicts' answers over the nested-body vocabulary.
pub(in crate::exec) fn body_projects_rows(body: &Query) -> bool {
    body.final_stage_projects_rows(&spills_concluding)
}

/// Whether any UNION arm of one stage projects a statement result of its
/// own — the stage-level entry of the shared body-descent skeleton
/// (ADR-0740) under [`spills_concluding`], over a stage's parts slice.
/// The slice is the type-level distinction: a whole NEXT-chained body is
/// not a stage, and only [`body_projects_rows`] — the FINAL-stage
/// cursor's one owner here — may hand one in.
/// `execute_query_seeded_in_scope` (in `call`) is the one stage-level
/// caller, naming the stage it runs; every other consumer reads
/// [`body_projects_rows`]. The privacy fence covers exec-level
/// consumers; `call`'s descendants stay on it by this doc, since an
/// item fenced to `crate::exec` remains nameable from them.
pub(in crate::exec) fn stage_projects_rows(parts: &[SingleQuery]) -> bool {
    relate_ir::stage_projects_rows(parts, &spills_concluding)
}

/// The executor's concluding-clause verdict — whether the clause
/// concluding an arm spills statement rows when it runs — over the
/// shared body-descent skeleton (ADR-0740): the planner's published
/// [`clause_projects_rows`] table plus the two refinements only this
/// layer can make, one exhaustive match: a `WHEN`/`ELSE` conditional
/// whose branch bodies are all unit output spills no rows (the per-row
/// driver's buckets stay empty), and a `CALL { … }` whose body concludes
/// unit output spills none either — except the batched form, which
/// keeps the table's unconditional answer: `CALL { … } IN TRANSACTIONS`
/// always spills rows (each batch's pass-through rows, `REPORT STATUS`
/// rows, `ON ERROR` pads), whatever its body — the one verdict arm the
/// naming twin deliberately does not share (a unit batched call stays
/// columnless there: its rows are the outer pass-through, not body
/// columns). `descend` is the skeleton's body descent — for this
/// verdict, [`body_projects_rows`]. Every concluding-clause policy reads
/// this one answer — the `CALL { … }` merge policy, a conditional
/// branch body's row-lessness and the NEXT-stage seeding policy
/// (through [`unit_output_clause`]) — so a unit conditional body is a
/// unit body everywhere: its caller's outer rows pass through, never
/// drop, and its `IN TRANSACTIONS` iterations report their status rows.
fn spills_concluding(clause: &Clause, descend: &dyn Fn(&Query) -> bool) -> bool {
    match clause {
        Clause::Conditional {
            branches,
            else_query,
        } => ConditionalBranches::new(branches, else_query.as_deref())
            .bodies()
            // The allocation-free any-branch short-circuit the per-row
            // fold needs: a conditional whose branches are all unit
            // bodies is itself unit output, so an empty result still
            // seeds the next stage with one row (ADR-0287) instead of
            // ending the chain.
            .any(|body| body.is_some_and(descend)),
        // The batched call always emits rows of its own — never judge it
        // by its body (a WHEN branch body concluding in `CALL { … } IN
        // TRANSACTIONS` dropped its batch rows under the body-classifying
        // spelling; main kept them) — the batched shape read through its
        // canonical helper, `in_transactions_body`.
        Clause::CallSubquery { query, .. } => {
            clause.in_transactions_body().is_some() || descend(query)
        }
        other => clause_projects_rows(other),
    }
}

/// The NEXT-seeding rule's concluding-clause verdict (ADR-0287): a
/// `CALL { … }` is a data write in that vocabulary even when its merged
/// rows are a statement result of its own — the one arm this rule adds
/// over [`spills_concluding`]; every other clause answers as the spills
/// verdict's negation, a clause that spills no rows making its part
/// unit output. Rides the shared verdict seam's shape — the clause,
/// with the skeleton's body descent handed back — like the two policies
/// the seam exists for.
fn unit_output_concluding(clause: &Clause, descend: &dyn Fn(&Query) -> bool) -> bool {
    match clause {
        Clause::CallSubquery { .. } => true,
        other => !spills_concluding(other, descend),
    }
}

/// Whether a finished stage seeds the next `NEXT` stage with one unit row
/// when its own result is empty (ADR-0287). Data-write parts
/// (`CREATE`/`MERGE`/`DELETE`/`SET`/`REMOVE`/`FOREACH`/`CALL { … }`) and
/// `FINISH` count, and so do schema/admin DDL parts — the IR-native
/// index/constraint variants outright, and `Clause::Catalog` exactly when
/// the canonical `relate-front` predicate says the command is NOT
/// row-producing. Row-producing catalog commands (the SHOW family and
/// `TERMINATE TRANSACTIONS`) keep their row semantics: they seed the next
/// stage from their projected rows, never with a unit row.
///
/// The stage walk and its invariants are the skeleton's
/// ([`relate_ir::stage_concluding_clauses`] — the all-form enumeration,
/// with the non-empty-stage and non-empty-part invariants surfaced
/// there, once); this fold only supplies the seeding rule's own
/// verdict ([`unit_output_concluding`]).
pub(in crate::exec) fn parts_have_unit_output<'p>(
    parts: impl Iterator<Item = &'p [Clause]>,
) -> bool {
    stage_concluding_clauses(parts)
        .all(|clause| unit_output_concluding(clause, &body_projects_rows))
}
