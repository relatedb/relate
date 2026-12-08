//! The per-clause classification vocabulary: the patterns a clause
//! carries, the names it reads from the incoming row, and the names a
//! `CALL (…)` clause's import list pulls in. Split from the clause-tree
//! walk (the LABS-311 size gate) as one self-contained family; `super`
//! re-exports the items.

use std::collections::HashSet;

use relate_names::SmallName;

use super::{fold_clause_mentioned, walk_clauses_at, ExprVarSink};
use crate::{CallScope, Clause, Expr, ExprRole};

/// The names a `CALL (vars) { … }` clause's import list reads from the
/// enclosing row — the one spelling of the import-list fact, consulted
/// by the per-clause pattern/import fold ([`super::fold_clause_mentioned`])
/// every clause-tree sink rides, and by the subquery mention walk
/// ([`crate::exists_outer_vars`]). The body is not entered here; it
/// reaches the enclosing row only through the import
/// (`COUNT { CALL (n) { RETURN 1 AS q } RETURN q }` mentions `n`
/// nowhere else, REL8-2028).
pub(crate) fn call_import_vars(clause: &Clause) -> &[SmallName] {
    match clause {
        Clause::CallSubquery {
            scope: CallScope::Vars(vars),
            ..
        } => vars,
        _ => &[],
    }
}

/// The patterns one clause carries — the one per-clause selection of the
/// pattern vocabulary, exhaustive over [`Clause`] so a new pattern-carrying
/// variant is a compile error here instead of a silent miss at every
/// consumer (the executor's read-set walk and the MATCH trim both read it).
pub(crate) fn clause_patterns(clause: &Clause) -> &[crate::PathPattern] {
    match clause {
        Clause::Match { patterns, .. } | Clause::Create { patterns } => patterns,
        Clause::Merge { pattern, .. } => std::slice::from_ref(pattern),
        Clause::Catalog(_)
        | Clause::Call { .. }
        | Clause::Delete { .. }
        | Clause::Set { .. }
        | Clause::Remove { .. }
        | Clause::With { .. }
        | Clause::Unwind { .. }
        | Clause::Return { .. }
        | Clause::CreateIndex { .. }
        | Clause::DropIndex { .. }
        | Clause::ShowIndexes
        | Clause::Finish
        | Clause::LoadCsv { .. }
        | Clause::CallSubquery { .. }
        | Clause::Conditional { .. }
        | Clause::Foreach { .. }
        | Clause::Use { .. } => &[],
    }
}

/// The read-set sink behind [`clause_read_vars`]: the one clause walk
/// under the non-descending policy — every expression it sees (either
/// role: a `SET`/`REMOVE` target is a read of the entity it mutates,
/// exactly the set the old per-arm collectors gathered) folded through
/// the one expr-collecting sink ([`ExprVarSink`]), and the per-clause
/// pattern/import fold ([`super::fold_clause_mentioned`]) — so the read
/// enumeration IS the walk table's arm list, never a second exhaustive
/// match over [`Clause`].
struct ReadVarSink<'v> {
    sink: ExprVarSink<'v>,
}

impl<'a> crate::walk_query::ClauseVisitor<'a> for ReadVarSink<'_> {
    fn enters_projections_and_bodies(&self) -> bool {
        false
    }

    fn on_clause(&mut self, clause: &'a Clause, _nested: bool) {
        fold_clause_mentioned(clause, self.sink.out);
    }

    fn on_expr(&mut self, expr: &'a Expr, role: ExprRole) -> std::ops::ControlFlow<()> {
        self.sink.on_expr(expr, role)
    }
}

/// Every name one clause reads from the incoming row, without descending
/// into a nested body: every pattern the clause carries (through the
/// walk's own pattern descent and the mention fold) and its own read
/// slots. The one per-clause read enumeration — the executor's MATCH
/// trim reads it instead of re-listing slots — derived from the one
/// clause walk ([`super::walk_clauses_at`] under the non-descending
/// policy, so the walk's arm list IS the read-slot list and a new read
/// slot is added once) plus the pattern/import collectors. A projection
/// (`WITH`/`RETURN`, the caller's position policy), a conditional body
/// and a `FOREACH`/`CALL { }` body are the caller's to enter.
pub fn clause_read_vars(clause: &Clause, out: &mut HashSet<String>) {
    let _ = walk_clauses_at(
        std::slice::from_ref(clause),
        false,
        &mut ReadVarSink {
            sink: ExprVarSink { out },
        },
    );
}
