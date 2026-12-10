//! REL8-3263: hoist a `WITH`-bound pure list generator into its `UNWIND`
//! so it streams instead of materializing. `UNWIND range(1, N) AS i`
//! streams through the generator's lazy source; the same range bound
//! through a variable (`WITH range(1, N) AS xs UNWIND xs AS i`) built the
//! whole list on the row and paid the expression cap. When the variable's
//! every later read is an `UNWIND`, the list is never needed: the rewrite
//! points the `UNWIND` at the generator itself and drops the binding.
//!
//! One canonical pass in the part rewrite family ([`crate::rewrite`]).
//! The gates, each stated where it lives: the generator is `range(...)`
//! with row-invariant, deterministic arguments ([`pure_generator`]);
//! every read of the alias after the binding is a top-level
//! `UNWIND xs AS _` (any other read keeps the list); a re-binding ends
//! the scan (shadowing); a `WITH` whose modifiers read the alias is not a
//! candidate; several `UNWIND`s of the alias each get the generator
//! (range is cheap and pure). Error behaviour is unchanged: the
//! generator's arguments evaluate through the same arg rules at the
//! `UNWIND`'s first pull per entering row — the same row cadence the
//! `WITH` evaluated them at.

use std::collections::HashSet;

use relate_ir::{Clause, Expr};

/// `range(...)` with row-invariant, deterministic arguments — the only
/// shape the hoist takes: any other list expression keeps its list.
fn pure_generator(expr: &Expr) -> bool {
    if !relate_ir::is_lazy_generator(expr) {
        return false;
    }
    if relate_ir::mentions_any_variable(expr) {
        return false;
    }
    !expr.any(&mut crate::volatile_keys::is_volatile_call)
}

/// The reads of `alias` in `clauses` are all top-level `UNWIND xs AS _`;
/// their indices come back. The veto and the empty case are one fact:
/// an empty answer is not a candidate.
fn only_unwind_reads(alias: &str, clauses: &[Clause]) -> Vec<usize> {
    let mut unwinds = Vec::new();
    for (i, clause) in clauses.iter().enumerate() {
        // The qualifying shape is checked before the walk: the walk's
        // expr callback would flag the UNWIND's own source read.
        if let Clause::Unwind { expression, .. } = clause {
            if matches!(expression, Expr::Variable(name) if name.with_str(|s| s == alias)) {
                unwinds.push(i);
                continue;
            }
        }
        // A re-binding ends the scan (shadowing): projection aliases and
        // UNWIND's own alias are the value-name binding surfaces.
        let binds_alias = match clause {
            Clause::With { items, .. } | Clause::Return { items, .. } => items.iter().any(|it| {
                it.alias
                    .as_ref()
                    .is_some_and(|a| a.with_str(|s| s == alias))
            }),
            Clause::Unwind { alias: a, .. } => a.with_str(|s| s == alias),
            _ => false,
        };
        if binds_alias {
            // A re-binding ends the scan (shadowing): the unwinds before
            // it read the pre-shadow binding and still qualify.
            break;
        }
        let blocked = std::cell::Cell::new(false);
        relate_ir::walk_clauses_with_roles(
            std::slice::from_ref(clause),
            &mut |c, nested| {
                // A nested body reading the alias correlates on it — not a
                // candidate; the alias's own UNWIND clause is exempt only
                // at the top level.
                if nested {
                    let mut reads = HashSet::new();
                    relate_ir::clause_read_vars(c, &mut reads);
                    if reads.contains(alias) {
                        blocked.set(true);
                    }
                }
            },
            &mut |expr, _role| {
                match expr {
                    Expr::Variable(name) if name.with_str(|s| s == alias) => blocked.set(true),
                    // A `*` expansion reads every name in scope.
                    Expr::Star => blocked.set(true),
                    _ => {}
                }
            },
            &mut |binding| {
                if binding.with_str(|s| s == alias) {
                    blocked.set(true);
                }
            },
        );
        if blocked.get() {
            // A read past the unwinds keeps the list: the binding must
            // stay, so the candidate is vetoed whole.
            return Vec::new();
        }
    }
    unwinds
}

/// One item's hoist decision, read-only: the alias / pure-generator /
/// only-UNWIND-reads gates. `true` is hoistable.
fn hoistable(item: &relate_ir::Projection, tail: &[Clause]) -> bool {
    let Some(alias) = item.alias.as_ref() else {
        return false;
    };
    if !pure_generator(&item.expr) {
        return false;
    }
    let alias = alias.with_str(|s| s.to_string());
    !only_unwind_reads(&alias, tail).is_empty()
}

/// Apply the hoist: the tail's qualifying `UNWIND` sources become the
/// generator. Runs after [`hoistable`] said so.
fn apply_hoist(item: &relate_ir::Projection, tail: &mut [Clause]) {
    let alias = item.alias.as_ref().expect("hoistable checked");
    let alias = alias.with_str(|s| s.to_string());
    for u in only_unwind_reads(&alias, tail) {
        let Clause::Unwind { expression, .. } = &mut tail[u] else {
            unreachable!("only_unwind_reads returns UNWIND indices");
        };
        *expression = item.expr.clone();
    }
}

/// The hoist, one part's clauses: each qualifying `WITH` item's alias is
/// inlined into its `UNWIND`s and the item dropped; a `WITH` left with no
/// items drops with it (its modifiers read no aliases — they were scanned).
pub(crate) fn hoist_unwind_generators(clauses: &mut Vec<Clause>) {
    let mut i = 0;
    while i < clauses.len() {
        // One match, mutable: the With sits at `i`, its UNWINDs past it —
        // the two borrows are disjoint by construction.
        let (head, tail) = clauses.split_at_mut(i + 1);
        let Clause::With {
            distinct,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            items,
            ..
        } = &mut head[i]
        else {
            i += 1;
            continue;
        };
        // A `WITH` with modifiers keeps its clause when its items empty
        // out: the rewrite skips it instead (an itemless `WITH` is not a
        // shape to synthesize).
        let bare = !(*distinct)
            && group_by.is_none()
            && order.is_empty()
            && skip.is_none()
            && limit.is_none()
            && where_clause.is_none();
        if !bare {
            i += 1;
            continue;
        }
        // Dropping the clause is sound only when the `WITH` leads the
        // part: it is a scope projection, and past position 0 its removal
        // would re-expose the earlier-bound names it dropped. A
        // single-item `WITH` past position 0 whose item would hoist is
        // skipped whole — the scope reset must survive.
        if i > 0 && items.len() == 1 && hoistable(&items[0], tail) {
            i += 1;
            continue;
        }
        items.retain(|item| {
            if hoistable(item, tail) {
                apply_hoist(item, tail);
                false
            } else {
                true
            }
        });
        if items.is_empty() && i == 0 {
            clauses.remove(i);
        } else {
            i += 1;
        }
    }
    // The same shape inside a `CALL { … }` body: each part's own list.
    // This pass recurses itself because it removes clauses: the crate's
    // one nested-scope recursion (`rewrite_part_with_outer`) works on a
    // slice, so the Vec-owning pipeline is the only home, and it is not
    // the recursed one.
    for clause in clauses.iter_mut() {
        if let Clause::CallSubquery { query, .. } = clause {
            for part in &mut query.parts {
                hoist_unwind_generators(&mut part.clauses);
            }
        }
    }
}

#[cfg(test)]
mod tests;
