//! The scope-ordered boolean-position pass: the boolean positions whose
//! operand a *binding* decides — a variable projected from a
//! statically-known expression (`WITH 1 AS x WHERE x`, live 2026.10.2 a
//! compile-time `Type mismatch: expected Boolean but was Integer`),
//! an `UNWIND`/`FOR` element from a homogeneous list, a pattern-bound
//! entity (`MATCH (n) … WHERE n` names `Node`), a subquery export, and
//! every expression over any of them (`NOT x`, `x AND true`, `x + 1`).
//! The front battery's env-less pass
//! ([`super::static_types::validate_static_operator_types`]) already
//! answered every operand its own text decides; this pass adds the
//! verdicts only the clause-ordered scope can reach, and its rejections
//! carry the same sentences the battery's do (one policy,
//! [`super::boolean_position`], two walks).
//!
//! The scope model is not this module's: [`BooleanScopeVisit`] supplies
//! the derived-type payload ([`super::static_result::DerivedType`]) to
//! the one scope-ordered clause walk ([`super::scope::ordered`]), the
//! pattern positions' kinds come from the canonical pattern walk's
//! argument-kind fold, and the payload derivations resolve through the
//! derived-type model's own environment. Deliberate under-approximation,
//! answered per row instead of at compile time (live types both): a
//! caller's *bound parameter* operand (`WHERE $p` with `p = 1` answers
//! `Type mismatch for parameter 'p': …` on the reference server) — the
//! pass reads only the statement text and its plan-cache placeholders,
//! which one cached plan fixes, so no plan-cache hit can flip a verdict
//! it made; and every quantifier/comprehension bound element (the
//! binder-shadow gap the sibling passes record too).
//!
//! A literal *spelling* keeps the planner's own pinned root rejection,
//! exactly as the battery's predicate roots do (`WHERE 1` answers the
//! planner's sentence, `WHERE x` over a typed binding answers this
//! pass's).

use relate_core::PreviewFeatures;
use relate_error::EngineError;
use relate_names::SmallName;
use relate_parser::{Clause, Expr, ReturnItem, Statement};

use crate::ast::boolean_slot::{for_each_boolean_slot, BooleanSlot};
use crate::ast::collect::binder_names;
use crate::ast::naming::effective_expr;
use crate::ast::tree::walk_expr;
use crate::ident_hash::{IdentHashMap, IdentHashSet};

use super::boolean_position::{reject_boolean_operand, reject_boolean_predicate};
use super::scope::pattern_usage::bind_clause_arg_kinds;
use super::scope::{shadowed_scope_kind, walk_scope_ordered, ScopeOrderedVisit};
use super::static_result::{derived_type_in, element_type, DerivedType};

/// The scope-ordered boolean-position pass's payload visitor: the
/// derived type each binding shape carries, and the boolean-position
/// checks every expression and predicate slot runs against the scope
/// the walk holds there.
struct BooleanScopeVisit {
    preview: PreviewFeatures,
}

/// The clause-scope environment of one check: the bindings the walk
/// holds, with the expression-local binder names shadowed through the
/// one shared scope lookup ([`shadowed_scope_kind`]) — a reference to
/// one reads the bound element (the recorded gap), never the
/// clause-scope twin it shadows.
struct ShadowedEnv<'a> {
    bindings: &'a IdentHashMap<SmallName, DerivedType>,
    shadowed: &'a IdentHashSet<SmallName>,
}

impl ShadowedEnv<'_> {
    fn resolve(&self, name: &SmallName) -> Option<DerivedType> {
        shadowed_scope_kind(self.bindings, self.shadowed, name).cloned()
    }
}

impl ScopeOrderedVisit<DerivedType> for BooleanScopeVisit {
    fn item_payload(
        &self,
        item: &ReturnItem,
        incoming: &IdentHashMap<SmallName, DerivedType>,
    ) -> Option<DerivedType> {
        derived_type_in(effective_expr(item), &|name| incoming.get(name).cloned())
    }

    fn unwind_payload(
        &self,
        source: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Option<DerivedType> {
        // An UNWIND/FOR source's element type: a list whose elements are
        // uniformly one decided kind binds the alias to that kind (live:
        // `UNWIND [1, 2] AS x` makes `x` an Integer) — the one
        // uniform-element fold, the same resolution `head()`'s return
        // reads.
        element_type(source, &|name| bindings.get(name).cloned())
            .map(|kind| DerivedType::Kind(*kind))
    }

    fn pattern_payloads(
        &self,
        clause: &Clause,
    ) -> Result<Vec<(SmallName, DerivedType)>, EngineError> {
        // The canonical pattern walk's argument-kind fold — the same one
        // walk the sibling scoped passes read — projected onto this
        // pass's payload type. The fold's one error is the
        // nested-quantified-path structural rejection a hand-built AST
        // can carry; it propagates as the typed error the scope pass
        // raises for the same shape, never a panic.
        let mut kinds = IdentHashMap::default();
        bind_clause_arg_kinds(clause, &mut kinds)?;
        Ok(kinds
            .into_iter()
            .map(|(name, kind)| (name, DerivedType::Kind(kind)))
            .collect())
    }

    fn check_expr(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Result<(), EngineError> {
        let shadowed = binder_names(expr)?;
        let env = ShadowedEnv {
            bindings,
            shadowed: &shadowed,
        };
        check_positions(expr, &env, self.preview)
    }

    fn check_predicate(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Result<(), EngineError> {
        // The one predicate-slot policy, against the scope the slot
        // reads — then the root's own nested positions (an `AND`, a
        // `NOT`, a `CASE WHEN`) walk under the same environment, built
        // once: the WITH's tail `WHERE` is the one predicate slot the
        // clause-root enumeration does not also hand to `check_expr`.
        let shadowed = binder_names(expr)?;
        let env = ShadowedEnv {
            bindings,
            shadowed: &shadowed,
        };
        let resolve = |name: &SmallName| env.resolve(name);
        reject_boolean_predicate(expr, self.preview, &resolve)?;
        check_positions(expr, &env, self.preview)
    }
}

/// Every expression node of one root: the one boolean-slot enumeration
/// ([`for_each_boolean_slot`]) answers each node's structural boolean
/// positions — the boolean operators' operands, every `CASE WHEN`
/// condition, a quantifier's or comprehension's inner `WHERE`, the
/// `allReduce()` predicate — against the already-built shadowed
/// environment (the caller collects the binder set once and hands it to
/// both the root policy and this walk).
fn check_positions(
    expr: &Expr,
    env: &ShadowedEnv<'_>,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    walk_expr(expr, &mut |expr| {
        let resolve = |name: &SmallName| env.resolve(name);
        for_each_boolean_slot(expr, &mut |operand, slot| match slot {
            BooleanSlot::Operand => reject_boolean_operand(operand, preview, &resolve),
            BooleanSlot::Predicate => reject_boolean_predicate(operand, preview, &resolve),
        })?;
        Ok(())
    })
}

/// The scope-ordered pass: the boolean positions over the bindings the
/// one scope-ordered clause walk holds at each clause. Scope-sensitive,
/// so it runs per top-level statement body — the sibling scoped passes'
/// entry shape — and its own walk covers the nested bodies.
pub(super) fn validate_scoped_boolean_positions(
    stmt: &Statement,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    let visit = BooleanScopeVisit { preview };
    let mut bindings = IdentHashMap::default();
    walk_scope_ordered(stmt, &mut bindings, &visit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(query: &str) -> Result<(), EngineError> {
        let stmt = relate_parser::parse(query).expect("parse");
        validate_scoped_boolean_positions(&stmt, PreviewFeatures::none())
    }

    fn rejection(query: &str) -> EngineError {
        check(query).expect_err(&format!("`{query}` must be rejected at compile time"))
    }

    fn sentence(query: &str) -> String {
        rejection(query).to_string()
    }

    /// The binding-decided shapes the live probes verified (2026.10.2):
    /// a projection's, an UNWIND element's, a pattern binding's, a
    /// subquery export's, each with the reference's own sentence.
    #[test]
    fn binding_decided_boolean_positions_reject_with_live_sentences() {
        for (query, expected) in [
            (
                "WITH 1 AS x WHERE x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH date('2024-01-01') AS d WHERE d RETURN d",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Date",
            ),
            (
                "MATCH (n) WITH n AS x WHERE x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Node",
            ),
            (
                "MATCH (n) WHERE n RETURN n",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Node",
            ),
            // A binding outside the arithmetic lattice surfaces the
            // operand error (probed 2026.10.2: `n - 2` names `Node`).
            (
                "MATCH (n) WHERE n - 2 RETURN n",
                "InvalidArgumentType: Type mismatch: expected Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime but was Node",
            ),
            (
                "UNWIND [1] AS x WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "CALL { RETURN 1 AS x } WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            // The operators and predicate slots over a binding, and the
            // arithmetic a binding feeds.
            (
                "WITH 1 AS x WHERE NOT x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WHERE x AND true RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN CASE WHEN x THEN 'a' ELSE 'b' END AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN ALL(y IN [1] WHERE x) AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN [y IN [1] WHERE x | y] AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x MATCH (n WHERE x) RETURN n",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WHERE x + 1 RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH n.x - n.y AS d WHERE d RETURN d",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
            ),
            // A list binding answers the list rule's binding arm — the
            // coercion sentence, however the list arrived (probed
            // 2026.10.2: a projected list literal and a var-length
            // relationship variable alike).
            (
                "WITH [1] AS xs WHERE xs RETURN xs",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "MATCH ()-[r*1..2]->() WITH r AS x WHERE x RETURN x",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "WITH [1] AS xs RETURN xs AND true AS c",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "WITH [1] AS xs RETURN all(x IN [1, 2] WHERE xs) AS c",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
        ] {
            assert_eq!(sentence(query), expected, "`{query}`");
        }
    }

    /// The controls: an undecided binding keeps the runtime's answer, a
    /// boolean binding is admitted, a literal spelling keeps the
    /// planner's own rejection, and an expression-local binder's
    /// variable never borrows its clause-scope twin's type.
    #[test]
    fn undecided_and_admitted_bindings_keep_their_answers() {
        for query in [
            "WITH n.x AS v WHERE v RETURN v",
            "MATCH (n) WHERE n.name RETURN n",
            "UNWIND [1, 'a'] AS x WITH x AS y WHERE y RETURN y",
            "UNWIND $l AS x WITH x AS y WHERE y RETURN y",
            "WITH true AS b WHERE b RETURN b",
            "WITH null AS z WHERE z RETURN z",
            "WITH 1 AS x WHERE $p RETURN x",
            "WITH 1 AS x MATCH (n) WHERE n.x RETURN n",
            // The quantifier's own variable shadows the clause-scope
            // twin inside its body.
            "WITH 1 AS p RETURN any(p IN ['a'] WHERE p) AS c",
            // A map comprehension's binders shadow the same way — the
            // one binder-table derivation (the map comprehension's
            // value binder was missing from the hand-spelled shadow set
            // this change first carried).
            "WITH 1 AS p RETURN {k : p IN {x: 1} WHERE p | k : p} AS c",
            // A literal spelling is the planner's, never this pass's.
            "WITH 1 AS x WHERE 1 RETURN x",
            "MATCH (n WHERE 1) RETURN n",
            "RETURN CASE WHEN 1 THEN 'a' ELSE 'b' END AS c",
        ] {
            check(query).unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }
}
