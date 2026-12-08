//! The expression-subquery body half of the expression-position rules:
//! the scope-aware visitor that validates every `EXISTS`/`COUNT`/
//! `COLLECT { … }` body from the scope its expression position actually
//! sees, and the read-resolution walk over one such body's own clauses
//! — split from the parent's clause dispatch (the LABS-311 size gate),
//! mirroring [`super::kind_rules`]: the parent holds the entry points
//! and the per-clause validators, this module the nested-body family.

use crate::ident_hash::IdentHashSet;
use relate_names::SmallName;

use relate_error::EngineError;
use relate_parser::{Clause, Expr, Statement};

use super::{validate_expression_constraints_in_clauses, validate_value_defs};
use crate::ast::collect::{
    check_expr_vars_defined, projected_names, stage_chain, union_chain, walk_expr_scoped,
    BinderStack, NameBinding, ScopedExprVisitor, StagePos,
};
use crate::ast::stmt_ref::StmtRef;
use crate::ast::tree::{walk_clause_expr_roots, walk_with_expr_positions};
use crate::call_scope::{
    advance_scope, bind_value_clauses, check_return_references, check_with_references,
    conditional_bodies, readd_carried, seeded_with_value_defs,
};
use crate::output_vars::compute_subquery_output_vars_seeded;
use crate::validate::scope::ExprScope;

/// The scope-aware expression visitor behind
/// [`validate_subquery_expressions`]: it validates each subquery body
/// inline, against the seed scope its expression position actually has
/// plus the comprehension/quantifier/`reduce` binders open where it
/// sits (REL8-2028). The binder events carry no rule of their own, so
/// the shared [`BinderStack`] only records them.
pub(super) struct SubqueryExprVisitor {
    seed: ExprScope,
    binders: BinderStack,
}

impl SubqueryExprVisitor {
    pub(super) fn new(seed: ExprScope) -> Self {
        Self {
            seed,
            binders: BinderStack::default(),
        }
    }
}

impl ScopedExprVisitor for SubqueryExprVisitor {
    // `enter_expr` is the one required event; this consumer's rule has no
    // shape inside an expression, only the bodies it validates.
    fn enter_expr(&mut self, _expr: &Expr) -> Result<(), EngineError> {
        Ok(())
    }

    fn bind_name(&mut self, name: &SmallName) -> Result<(), EngineError> {
        self.binders.bind(name);
        Ok(())
    }

    fn unbind_name(&mut self) -> Result<(), EngineError> {
        self.binders.unbind();
        Ok(())
    }

    fn subquery_body(&mut self, statement: &Statement) -> Result<(), EngineError> {
        let mut inner = self.seed.clone();
        // The binders open at the body (a comprehension's element, a
        // quantifier's or `reduce`'s variables) are in scope for it.
        inner.bind_names(self.binders.names().iter().cloned());
        // Captured before the walk below: it commits projections into
        // its own carrier, and the body's read walk must seed from the
        // position's view, not the walk's end state.
        let enclosing = inner.name_snapshot();
        validate_value_defs(StmtRef::Real(statement).all_value_defs(), &mut inner)?;
        validate_expression_constraints_in_clauses(&statement.clauses, &mut inner)?;
        validate_subquery_body_items(statement, &enclosing)
    }
}

/// One expression subquery's body (`EXISTS` / `COUNT` / `COLLECT`
/// `{ … }`), seen against the enclosing row: the body's frame is
/// isolated — its own bindings may shadow outer names, nothing inside
/// it collides — so this walk carries no collision or alias rule, only
/// the read resolution: every projection item (a WITH's items and
/// trailing `WHERE`/`ORDER BY`/`SKIP`/`LIMIT`, a RETURN's items and
/// trailing page, an `UNWIND`'s source) resolves against the enclosing
/// names plus the body's own bindings, with `advance_scope` threading
/// the one lifecycle across the clauses, UNION arms, nested bodies and
/// `NEXT` stages — an unbound name, including one inside the operand a
/// boolean constant fold later discards, is the compile-time
/// `UndefinedVariable` here like everywhere else.
fn validate_subquery_body_items(
    stmt: &Statement,
    enclosing: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    let base_enclosing =
        seeded_with_value_defs(&stmt.value_defs, enclosing, &IdentHashSet::default())?;
    for arm in union_chain(stmt) {
        let mut arm_enclosing = base_enclosing.clone();
        let mut scope = arm_enclosing.clone();
        for (stage, pos) in stage_chain(arm) {
            // The head stage's statement-level definitions are the ones
            // `arm`'s inherited `arm_enclosing` already carries; a
            // non-head stage's are its own.
            if pos == StagePos::Next {
                bind_value_clauses(&stage.value_defs, &mut scope, &mut arm_enclosing)?;
            }
            let mut stage_arm_consts = IdentHashSet::default();
            bind_value_clauses(&stage.arm_value_defs, &mut scope, &mut stage_arm_consts)?;
            for clause in &stage.clauses {
                match clause {
                    Clause::Return(rc) => {
                        check_return_references(rc, &scope)?;
                        scope = projected_names(&rc.items, &scope);
                    }
                    Clause::With(wc) => {
                        check_with_references(wc, &scope, &projected_names(&wc.items, &scope))?;
                    }
                    Clause::Unwind(uw) => check_expr_vars_defined(&uw.expr, &scope)?,
                    Clause::LoadCSV(lc) => check_expr_vars_defined(&lc.source, &scope)?,
                    Clause::CallSubquery(csq) => {
                        validate_subquery_body_items(&csq.statement, &scope)?;
                    }
                    Clause::Conditional(cc) => {
                        for body in conditional_bodies(cc) {
                            validate_subquery_body_items(body, &scope)?;
                            // The arm's exported columns, derived through
                            // the seeded entry the enclosing scope is in
                            // hand for (the same names the arm's own walk
                            // just resolved against), so a projection
                            // inside the arm sees them; an arm with no
                            // terminating projection exports nothing —
                            // stated, not defaulted to it.
                            if let Some(exports) = compute_subquery_output_vars_seeded(body, &scope)
                            {
                                scope.extend(exports);
                            }
                        }
                    }
                    _ => {}
                }
                advance_scope(&mut scope, clause);
                readd_carried(&mut scope, &arm_enclosing);
                readd_carried(&mut scope, &stage_arm_consts);
            }
            // The stage-local constants' NEXT-boundary retention — the
            // one fold, retained set and enclosing exception inside it.
            let surviving = crate::validate::scope::stage_consts_past_next(
                stage,
                &stage_arm_consts,
                &arm_enclosing,
            );
            for name in &stage_arm_consts {
                if !surviving.contains(name) {
                    scope.remove(name);
                }
            }
        }
    }
    Ok(())
}

/// Walk one clause's expression roots with the scope-aware visitor, which
/// validates every subquery body it meets from the scope that expression
/// position actually sees: the clause's expression view (the input plus the
/// clause's own bindings, plus a WITH's projection for its WHERE and ORDER
/// BY) — except the one input-sensitive position, a WITH's projection items,
/// whose bodies seed from the clause's input (the items evaluate against it,
/// never against the projection their sibling items define). The CALL
/// boundary is cleared either way: an expression subquery sees the enclosing
/// row, no boundary to enforce.
pub(super) fn validate_subquery_expressions(
    clause: &Clause,
    scope: &ExprScope,
) -> Result<(), EngineError> {
    match clause {
        // The position-sensitive clause: the projection items under the
        // input, the WHERE/ORDER BY/SKIP/LIMIT expressions under the
        // projection view.
        Clause::With(wc) => {
            let mut items = SubqueryExprVisitor::new(scope.subquery_item_seed());
            let mut rest = SubqueryExprVisitor::new(scope.subquery_body_seed(clause));
            walk_with_expr_positions(
                wc,
                &mut |expr| walk_expr_scoped(expr, &mut items),
                &mut |expr| walk_expr_scoped(expr, &mut rest),
            )?;
        }
        // Every other clause's expressions all read one scope: the
        // post-bind carrier (its expression view).
        _ => {
            let mut visitor = SubqueryExprVisitor::new(scope.subquery_body_seed(clause));
            let mut roots =
                |expr: &Expr| -> Result<(), EngineError> { walk_expr_scoped(expr, &mut visitor) };
            walk_clause_expr_roots(clause, &mut roots)?;
        }
    }
    Ok(())
}
