//! The boolean-position policy: which rule, if any, an operand in a
//! boolean position (a predicate root, a boolean operator's operand, the
//! `allReduce()` predicate) violates — ADR-0566's literal rule, ADR-0715's
//! list rule, and the derived-type rule ([`super::static_result`]: a
//! builtin call's declared return, an arithmetic result) — and each
//! answer's rejection through the position's own sentence binding. It
//! sits above the literal vocabulary ([`super::static_literal`]) and the
//! derived-type model, which import nothing from it; the positions
//! (`static_types`, `static_calls`) read it.

use relate_core::{builtin_returns_list, PreviewFeatures};
use relate_error::{EngineError, ErrorKind};
use relate_parser::Expr;

use crate::ast::tree::{contains_call_matching, unparen};

use super::functions::function_passes_name_gate;
use super::static_literal::{list_construction, ListConstruction};
use super::static_result::{derived_type, judges_arity, DerivedType};

/// The boolean-position policy's answer for one operand, stated as the
/// type it is — one flat vocabulary, no nesting: a rule violation (each
/// carrying what its rejection sentence needs), or no violation.
pub(super) enum BooleanOperandCheck {
    /// The operand may hold a boolean — or no rule here answers for it.
    Admitted,
    /// ADR-0715's list rule, a list by construction: the construction
    /// selects the coercion sentence (a list comprehension carries the
    /// reference server's own `SyntaxError` sentence, the others the
    /// shared `TypeError` one).
    ListConstructed(ListConstruction),
    /// ADR-0715's list rule, a direct builtin call whose catalog-declared
    /// return type is a list: the shared `TypeError` coercion sentence.
    ListReturningBuiltin,
    /// An operand whose type semantic analysis decides and that can never
    /// be a boolean ([`super::static_result`]): ADR-0566's literal rule (a
    /// literal of another kind) and the derived-type rule — a builtin
    /// call's declared return (the temporal-returning family's included:
    /// constructors, clock spellings and value accessors), an arithmetic
    /// result, possibly a union (`Float, Integer or Duration` for
    /// `null * 2`).
    NonBoolean(DerivedType),
}

impl BooleanOperandCheck {
    /// One position's rejection decision for this answer: the
    /// operand-mismatch rule renders the type's CamelCase name through the
    /// caller's own sentence binding (one dispatcher, so no position
    /// restates the arm set), and the list rule's arms select the
    /// coercion sentence by their source — a list comprehension the
    /// reference server's own `SyntaxError` sentence, the `COLLECT { … }`
    /// and pattern comprehensions and the builtin calls ADR-0715's shared
    /// `TypeError` one.
    pub(super) fn reject(
        self,
        operand_mismatch: impl FnOnce(&str) -> EngineError,
    ) -> Result<(), EngineError> {
        match self {
            Self::NonBoolean(ty) => Err(operand_mismatch(&ty.camel_name())),
            Self::ListConstructed(ListConstruction::Comprehension) => {
                Err(list_comprehension_predicate_error())
            }
            Self::ListConstructed(
                ListConstruction::CollectSubquery | ListConstruction::PatternComprehension,
            )
            | Self::ListReturningBuiltin => Err(list_returning_builtin_error()),
            Self::Admitted => Ok(()),
        }
    }
}

/// ADR-0715's rejection: the reference server's coercion sentence for a
/// list-returning builtin call in a boolean position, `TypeError` class
/// — the one sentence binding every boolean position reads for the list
/// rule (positions that pin their own operand-mismatch sentence keep it
/// for that rule).
fn list_returning_builtin_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::TypeError,
        "invalid coercion. Cannot coerce LIST to BOOLEAN.",
    )
}

/// The list comprehension's own rejection: the reference server's
/// coercion sentence for a `[x IN xs | …]` in a boolean position,
/// `SyntaxError` class — a statically-known list type refused during
/// semantic analysis, naming the `NOT isEmpty(…)` remedy.
fn list_comprehension_predicate_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::SyntaxError,
        "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
    )
}

/// The boolean-position policy, detection stated once: which rule (if
/// any) the operand violates — the list rule (a construction shape or a
/// list-returning call), then the operand-mismatch rule over its one
/// derived type. A preview-gated name whose feature the store's
/// resolved set (`preview`) leaves off is not this policy's call: the
/// admission gate, later in the boundary's validation sequence, answers
/// it as the ordinary unknown function (ADR-0497 §4), so the policy
/// admits it rather than answer for a name the catalogue must not list.
/// The deferral is position-independent — one subtree-wide guard ahead
/// of every rule, so a closed gated name defers the policy from any
/// nesting (the operand itself, a typed wrapper's argument, an
/// arithmetic operand, a construction's source) instead of letting the
/// wrapper's own rule judge the position around it; once enabled the
/// name is judged like any other builtin. Every boolean position reads
/// this one classifier and binds its own sentence and class to the
/// violation: `static_types`' operator arms and predicate roots, and
/// `static_calls`' `allReduce()` predicate.
pub(super) fn boolean_operand_check(
    operand: &Expr,
    preview: PreviewFeatures,
) -> BooleanOperandCheck {
    // The gated-name deferral: the one preview guard, ahead of the list
    // and derived rules alike, over the operand's whole expression
    // subtree (subqueries stay opaque — their bodies are the admission
    // gate's own walk).
    if contains_call_matching(
        operand,
        |_, _| true,
        |name| !function_passes_name_gate(name, preview),
    ) {
        return BooleanOperandCheck::Admitted;
    }
    if let Some(shape) = list_construction(operand) {
        return BooleanOperandCheck::ListConstructed(shape);
    }
    let operand = unparen(operand);
    if let Expr::FunctionCall(call) = operand {
        // The list table demands the lower-case spelling.
        let name = call.name.with_str(str::to_ascii_lowercase);
        // A call whose argument count its own contracts refuse is
        // another rule's to answer first (the call's arity error) — the
        // one well-formedness guard both call rules consult.
        if !judges_arity(&name, call.args.len()) {
            return BooleanOperandCheck::Admitted;
        }
        if builtin_returns_list(&name) {
            return BooleanOperandCheck::ListReturningBuiltin;
        }
    }
    match derived_type(operand) {
        Some(ty) if !ty.may_be_boolean() => BooleanOperandCheck::NonBoolean(ty),
        _ => BooleanOperandCheck::Admitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_core::PreviewFeature;

    use crate::ast::tree::tests::return_expr_of;

    fn check(expr: &str, preview: PreviewFeatures) -> BooleanOperandCheck {
        boolean_operand_check(&return_expr_of(&format!("RETURN {expr} AS c")), preview)
    }

    /// The classifier's typed answers: a parenthesised comprehension is
    /// its construction, a list builtin its own variant, a literal or
    /// constant arithmetic of another kind the operand mismatch.
    #[test]
    fn the_classifier_answers_each_rule_with_its_own_variant() {
        let none = PreviewFeatures::none();
        for expr in ["[x IN [1] | x]", "([x IN [1] | x])"] {
            assert!(
                matches!(
                    check(expr, none),
                    BooleanOperandCheck::ListConstructed(ListConstruction::Comprehension)
                ),
                "`{expr}`"
            );
        }
        assert!(matches!(
            check("tail([1])", none),
            BooleanOperandCheck::ListReturningBuiltin
        ));
        for (expr, name) in [
            ("1", "Integer"),
            ("-1", "Integer"),
            ("'s'", "String"),
            ("[1]", "List"),
            ("1 + 1", "Integer"),
        ] {
            assert!(
                matches!(check(expr, none), BooleanOperandCheck::NonBoolean(ty) if ty.camel_name() == name),
                "`{expr}`"
            );
        }
        assert!(matches!(check("true", none), BooleanOperandCheck::Admitted));
        // A malformed call is its own arity rule's to answer first, list
        // and derived calls alike.
        for expr in ["tail()", "tail([1], [2])", "size()"] {
            assert!(
                matches!(check(expr, none), BooleanOperandCheck::Admitted),
                "`{expr}`"
            );
        }
    }

    /// A gated name follows the resolved preview set: admitted (left to
    /// the admission gate) while its feature is off, judged by the list
    /// rule once enabled.
    #[test]
    fn a_gated_name_follows_the_resolved_preview_set() {
        let expr = "coll.zip([1], [2])";
        assert!(matches!(
            check(expr, PreviewFeatures::none()),
            BooleanOperandCheck::Admitted
        ));
        assert!(matches!(
            check(
                expr,
                PreviewFeatures::none().with_feature(PreviewFeature::CollectionZip)
            ),
            BooleanOperandCheck::ListReturningBuiltin
        ));
    }

    /// The deferral is position-independent: a closed gated name nested
    /// anywhere in the operand — a typed wrapper's argument, a
    /// list-returning wrapper's, an arithmetic operand, a construction's
    /// source — defers the whole policy to the admission gate, never the
    /// wrapper's own rule; once enabled, the wrapper is judged exactly as
    /// an ungated name would be.
    #[test]
    fn a_nested_gated_name_defers_the_policy_from_every_position() {
        let off = PreviewFeatures::none();
        let on = PreviewFeatures::none().with_feature(PreviewFeature::CollectionZip);
        for expr in [
            "size(coll.zip([1], [2]))",
            "tail(coll.zip([1], [2]))",
            "coll.zip([1], [2]) + [3]",
            "1 + size(coll.zip([1], [2]))",
            "[x IN coll.zip([1], [2]) | x]",
        ] {
            assert!(
                matches!(check(expr, off), BooleanOperandCheck::Admitted),
                "`{expr}` must defer to the admission gate while its feature is off"
            );
        }
        assert!(matches!(
            check("size(coll.zip([1], [2]))", on),
            BooleanOperandCheck::NonBoolean(ty) if ty.camel_name() == "Integer"
        ));
        assert!(matches!(
            check("tail(coll.zip([1], [2]))", on),
            BooleanOperandCheck::ListReturningBuiltin
        ));
        assert!(matches!(
            check("[x IN coll.zip([1], [2]) | x]", on),
            BooleanOperandCheck::ListConstructed(ListConstruction::Comprehension)
        ));
    }
}
