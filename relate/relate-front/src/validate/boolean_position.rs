//! The boolean-position policy: which rule, if any, an operand in a
//! boolean position (a predicate root, a boolean operator's operand, the
//! `allReduce()` predicate) violates — ADR-0566's literal rule, ADR-0715's
//! list rule, and the derived-type rule ([`super::static_result`]: a
//! builtin call's declared return, an arithmetic result) — and each
//! answer's rejection through the position's own sentence binding. It
//! sits above the literal vocabulary ([`super::static_literal`]) and the
//! derived-type model, which import nothing from it; the positions
//! (`static_types`, `static_calls`) read it.

use relate_core::{builtin_returns_list, PreviewFeatures, StaticArgKind};
use relate_error::{EngineError, ErrorKind};
use relate_parser::Expr;

use crate::agg::{
    aggregate_kind, contains_aggregation_anywhere, is_collect_aggregate, AggregateArity,
    AggregateKind,
};
use crate::ast::tree::{contains_call_matching, unparen};

use super::functions::function_passes_name_gate;
use super::static_literal::{is_literal_spelling, list_construction};
use super::static_result::{
    arithmetic_operand_mismatch, derived_type_in, judges_arity, DerivedType, TypeEnv,
};

/// Whether the position being checked types an aggregating call's
/// return ([`super::static_result::aggregate_return`]) or leaves every
/// aggregate-bearing operand to the aggregation-placement rules that own
/// it. The reference engine (2026.10.2, probed 2026-12-05) types a
/// projection item's boolean operands — `RETURN count(*) OR true` is the
/// compile-time mismatch — while every predicate slot and every
/// non-projection expression answers the aggregation-placement error
/// first (`WHERE count(*) OR true`, `SET n.x = count(*) OR true`); the
/// env-less battery is position-blind, so it always defers, and the
/// scope-ordered pass constructs the one typed position it can name (a
/// projection item) at its visitor method — the position lives there,
/// and travels as this policy's two slot rejections.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AggregateOperands {
    /// A projection item's expression: an aggregating call's return is
    /// typed like any other derived type.
    Typed,
    /// A position the aggregation-placement rules answer first: an
    /// aggregate anywhere in the operand defers to them.
    PlacementsOwn,
}

impl AggregateOperands {
    /// The operand-slot rejection this position reads: the classifier
    /// through the position's aggregate policy, the operand-mismatch
    /// sentence binding it.
    pub(super) fn reject_operand(
        self,
        operand: &Expr,
        preview: PreviewFeatures,
        env: TypeEnv<'_>,
    ) -> Result<(), EngineError> {
        boolean_operand_check_in(operand, preview, env, self).reject(boolean_mismatch)
    }

    /// The predicate-slot rejection this position reads: the literal
    /// carve-out (a literal *spelling* keeps the planner's own pinned
    /// 42N06 rejection), then the operand policy — the carve-out plus a
    /// delegation, stated once.
    pub(super) fn reject_predicate(
        self,
        expr: &Expr,
        preview: PreviewFeatures,
        env: TypeEnv<'_>,
    ) -> Result<(), EngineError> {
        if is_literal_spelling(expr) {
            return Ok(());
        }
        self.reject_operand(expr, preview, env)
    }
}

/// The boolean-position policy's answer for one operand, stated as the
/// type it is — one flat vocabulary, no nesting: a rule violation (each
/// carrying what its rejection sentence needs), or no violation.
pub(super) enum BooleanOperandCheck {
    /// The operand may hold a boolean — or no rule here answers for it.
    Admitted,
    /// ADR-0715's list rule: a statically-known list, however it arrived
    /// — a construction (a comprehension, a `COLLECT { … }` subquery, a
    /// pattern comprehension), a call whose declared return is a list
    /// (a catalog row like `tail` or `keys`, the `collect` aggregate's
    /// kind-decided return), or a variable whose scope binding carries a
    /// list type. One arm: the reference answers every origin with the
    /// one coercion sentence (live 2026.10.2, probed 2026-12-05), so the
    /// origins stay in the detecting branches' comments and the tests,
    /// never in the outcome type.
    ListCoercion,
    /// An operand whose type semantic analysis decides and that can never
    /// be a boolean ([`super::static_result`]): ADR-0566's literal rule (a
    /// literal of another kind) and the derived-type rule — a builtin
    /// call's declared or argument-decided return (`head([1])`,
    /// `coalesce(1, 2)`), an aggregating call's kind-decided return
    /// (`count(*)`), an arithmetic result, possibly a union
    /// (`Float, Integer or Duration` for `null * 2`).
    NonBoolean(DerivedType),
    /// An arithmetic operand error inside the operand — a decided operand
    /// that admits no valid pair under its operator
    /// ([`arithmetic_operand_mismatch`]: `WHERE 'a' * 2` is
    /// `Type mismatch: expected Float, Integer or Duration but was
    /// String`). The reference answers it ahead of the boolean position's
    /// own mismatch sentence, so the policy carries the authored error
    /// itself.
    OperandMismatch(EngineError),
}

impl BooleanOperandCheck {
    /// One position's rejection decision for this answer: the
    /// operand-mismatch rule renders the type's CamelCase name through the
    /// caller's own sentence binding (one dispatcher, so no position
    /// restates the arm set), the list rule's every arm one sentence —
    /// the reference server's coercion refusal naming the `NOT isEmpty(…)`
    /// remedy, however the list arrived (a construction, a call, a
    /// binding — probed 2026.10.2) — and an operand error passes through
    /// as the authored sentence it already is.
    pub(super) fn reject(
        self,
        operand_mismatch: impl FnOnce(&str) -> EngineError,
    ) -> Result<(), EngineError> {
        match self {
            Self::NonBoolean(ty) => Err(operand_mismatch(&ty.camel_name())),
            Self::ListCoercion => Err(list_coercion_error()),
            Self::OperandMismatch(error) => Err(error),
            Self::Admitted => Ok(()),
        }
    }
}

/// The one operand-mismatch sentence binding the full-policy boolean
/// positions share — the battery's (`static_types`) and the
/// scope-ordered pass's (`boolean_scope`): the `InvalidArgumentType`
/// class with the type's CamelCase name, the shape the operator arms'
/// [`require_boolean_operand`](super::static_types) and both passes'
/// predicate roots render.
pub(super) fn boolean_mismatch(kind: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidArgumentType,
        format!("Type mismatch: expected Boolean but was {kind}"),
    )
}

/// The one position-blind operand-slot policy the front battery's
/// dispatch (`static_types`, env-less) and every predicate slot's root
/// read: an aggregate anywhere in the operand defers to the
/// aggregation-placement rules ([`AggregateOperands::PlacementsOwn`]'s
/// verdicts, bound once here so the battery's arms never spell the
/// position).
pub(super) fn reject_boolean_operand(
    expr: &Expr,
    preview: PreviewFeatures,
    env: TypeEnv<'_>,
) -> Result<(), EngineError> {
    AggregateOperands::PlacementsOwn.reject_operand(expr, preview, env)
}

/// The one position-blind predicate-slot policy: the literal carve-out,
/// then the operand policy — the operand twin plus the carve-out,
/// delegated.
pub(super) fn reject_boolean_predicate(
    expr: &Expr,
    preview: PreviewFeatures,
    env: TypeEnv<'_>,
) -> Result<(), EngineError> {
    AggregateOperands::PlacementsOwn.reject_predicate(expr, preview, env)
}

/// ADR-0715's rejection: the reference server's coercion refusal for a
/// statically-known list in a boolean position, however the list
/// arrived — a construction, a list-returning call, a binding — naming
/// the `NOT isEmpty(…)` remedy under the `SyntaxError` class (live
/// 2026.10.2, probed 2026-12-05: the builtin-call arm answers this same
/// sentence, the split it carried through 2026.09 gone).
fn list_coercion_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::SyntaxError,
        "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
    )
}

/// A malformed aggregating call's own arity rejection, surfaced by the
/// policy ahead of its own mismatch — the relate-ir contract's own
/// sentences and classes ([`AggregateArity::error`]'s mapping: a
/// misspelled single-input call the 42I13-shaped arity rejection, a
/// short-handed percentile call the type rejection), restated for the
/// semantic channel the aggregation module's `arity_rejection` uses.
/// The single-input arm is the unreachable backstop — the aggregation
/// pass rejects those calls first — kept so a new arity class fails to
/// compile here until its rejection is decided.
fn aggregate_arity_error(kind: AggregateKind, name: &str, got: usize) -> EngineError {
    match kind.arity() {
        AggregateArity::SingleInput => EngineError::semantic(
            ErrorKind::InvalidNumberOfArguments,
            format!("{name}(input) requires exactly one argument, got {got}"),
        ),
        AggregateArity::PercentilePair => {
            EngineError::semantic(ErrorKind::TypeError, "percentile needs two arguments")
        }
    }
}

/// The boolean-position policy, detection stated once: which rule (if
/// any) the operand violates — the list rule (a construction shape, a
/// list-returning call, or a binding whose carried type is a list), then
/// the operand-mismatch rule over its one derived type, then the
/// arithmetic operand error a declining type hides. A preview-gated name
/// whose feature the store's resolved set (`preview`) leaves off is not
/// this policy's call: the admission gate, later in the boundary's
/// validation sequence, answers it as the ordinary unknown function
/// (ADR-0497 §4), so the policy admits it rather than answer for a name
/// the catalogue must not list. The deferral is position-independent —
/// one subtree-wide guard ahead of every rule, so a closed gated name
/// defers the policy from any nesting (the operand itself, a typed
/// wrapper's argument, an arithmetic operand, a construction's source)
/// instead of letting the wrapper's own rule judge the position around
/// it; once enabled the name is judged like any other builtin. The
/// aggregate guard ([`AggregateOperands::PlacementsOwn`]) is the same
/// shape one rule later: an aggregate anywhere in the operand defers to
/// the aggregation-placement rules, which answer it first in every
/// position but a projection item. Every boolean position reads this one
/// classifier (or its scope-ordered twin, [`boolean_operand_check_in`])
/// and binds its own sentence and class to the violation:
/// `static_types`' operator arms and predicate roots, and
/// `static_calls`' `allReduce()` predicate.
pub(super) fn boolean_operand_check(
    operand: &Expr,
    preview: PreviewFeatures,
) -> BooleanOperandCheck {
    boolean_operand_check_in(
        operand,
        preview,
        &|_| None,
        // The env-less battery is position-blind: an aggregate's typing
        // is the scope-ordered pass's to state, from the position it can
        // name.
        AggregateOperands::PlacementsOwn,
    )
}

/// [`boolean_operand_check`] with a scope environment: a variable reads
/// its binding's carried type through `env` — a `WITH` projection's, an
/// `UNWIND` element's, a pattern binding's — and every rule that sees
/// the operand's derived type resolves through the same environment;
/// `aggregates` is the calling position's own answer for aggregating
/// calls ([`AggregateOperands`]).
pub(super) fn boolean_operand_check_in(
    operand: &Expr,
    preview: PreviewFeatures,
    env: TypeEnv<'_>,
    aggregates: AggregateOperands,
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
    // The aggregate deferral: in a position the aggregation-placement
    // rules own, an aggregate anywhere in the operand — a bare `count(*)`
    // or one nested in the arithmetic around it — defers to them (a
    // MATCH `WHERE count(*) OR true` is the aggregation error the
    // reference answers first, probed 2026.10.2), never this policy's
    // own mismatch.
    if aggregates == AggregateOperands::PlacementsOwn && contains_aggregation_anywhere(operand) {
        return BooleanOperandCheck::Admitted;
    }
    // A list by construction: a comprehension, a `COLLECT { … }`
    // subquery, a pattern comprehension.
    if list_construction(operand).is_some() {
        return BooleanOperandCheck::ListCoercion;
    }
    let operand = unparen(operand);
    if let Expr::FunctionCall(call) = operand {
        // The list table demands the lower-case spelling.
        let name = call.name.with_str(str::to_ascii_lowercase);
        // A call whose argument count its own contracts refuse is
        // another rule's to answer first (the call's arity error) — the
        // one well-formedness guard both call rules consult. The
        // aggregating names carry no contract here — their arity is the
        // aggregate contracts' own rejection — so this guard never
        // answers for them; the derived-type model's aggregate arm
        // declines a call outside its kind's contract, whichever side of
        // this pass that rejection fires on.
        if !judges_arity(&name, call.args.len()) {
            return BooleanOperandCheck::Admitted;
        }
        if builtin_returns_list(&name) {
            return BooleanOperandCheck::ListCoercion;
        }
        // The `collect` aggregate's kind-decided return is a list (live
        // 2026.10.2 types it like any list-returning call), so the list
        // rule answers for it — never the operand-mismatch rule its
        // `List` derived type would raise. The one canonical collect
        // predicate, alias-aware.
        if is_collect_aggregate(&name) {
            return BooleanOperandCheck::ListCoercion;
        }
        // A call outside its kind's arity contract is its own rejection's
        // to answer first (the reference types bottom-up): the
        // single-input contracts' rejections fire in the aggregation
        // pass, ahead of this one, while the percentile pair's is an
        // eval-site check (ADR-0225) an aggregate the absorbing-constant
        // fold never evaluates would escape — so the policy surfaces it
        // here, the arithmetic operand error's pass-through shape.
        if let Some(kind) = aggregate_kind(&name) {
            if call.args.len() != kind.arity().required() {
                return BooleanOperandCheck::OperandMismatch(aggregate_arity_error(
                    kind,
                    &name,
                    call.args.len(),
                ));
            }
        }
    }
    // A variable whose scope binding carries a statically-known list
    // type (`WITH [1, 2] AS xs … WHERE xs`, a var-length relationship
    // variable passed through a projection) — however the list arrived.
    if let Expr::Variable(name) = operand {
        if let Some(DerivedType::Kind(StaticArgKind::List(_))) = env(name) {
            return BooleanOperandCheck::ListCoercion;
        }
    }
    match derived_type_in(operand, env) {
        Some(ty) if !ty.may_be_boolean() => BooleanOperandCheck::NonBoolean(ty),
        _ => match arithmetic_operand_mismatch(operand, env) {
            Some(error) => BooleanOperandCheck::OperandMismatch(error),
            None => BooleanOperandCheck::Admitted,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_core::PreviewFeature;
    use relate_names::SmallName;

    use crate::ast::tree::tests::return_expr_of;

    fn check(expr: &str, preview: PreviewFeatures) -> BooleanOperandCheck {
        boolean_operand_check(&return_expr_of(&format!("RETURN {expr} AS c")), preview)
    }

    /// One binding in the scope environment: the name `bound` carries
    /// `ty`, every other name is undecided.
    fn env_with(ty: Option<DerivedType>) -> impl Fn(&SmallName) -> Option<DerivedType> {
        move |name: &SmallName| {
            name.with_str(|name| name == "bound")
                .then(|| ty.clone())
                .flatten()
        }
    }

    fn check_in(
        expr: &str,
        preview: PreviewFeatures,
        ty: Option<DerivedType>,
        aggregates: AggregateOperands,
    ) -> BooleanOperandCheck {
        boolean_operand_check_in(
            &return_expr_of(&format!("RETURN {expr} AS c")),
            preview,
            &env_with(ty),
            aggregates,
        )
    }

    /// The classifier's typed answers: a parenthesised comprehension is
    /// its construction, a list builtin its own variant, a literal or
    /// constant arithmetic of another kind the operand mismatch, an
    /// ill-paired arithmetic operand the operand error.
    #[test]
    fn the_classifier_answers_each_rule_with_its_own_variant() {
        let none = PreviewFeatures::none();
        for expr in ["[x IN [1] | x]", "([x IN [1] | x])"] {
            assert!(
                matches!(check(expr, none), BooleanOperandCheck::ListCoercion),
                "`{expr}`"
            );
        }
        assert!(matches!(
            check("tail([1])", none),
            BooleanOperandCheck::ListCoercion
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
        // A decided ill-paired arithmetic operand is the operand error
        // — the authored sentence it carries names the operator's
        // signature (probed 2026.10.2).
        for (expr, sentence) in [
            (
                "'a' * 2",
                "Type mismatch: expected Float, Integer or Duration but was String",
            ),
            (
                "date() - 2",
                "Type mismatch: expected Duration but was Integer",
            ),
        ] {
            assert!(
                matches!(&check(expr, none), BooleanOperandCheck::OperandMismatch(error) if error.to_string().contains(sentence)),
                "`{expr}`"
            );
        }
    }

    /// An aggregating call's boolean operand: the position decides. A
    /// projection item's check types the kind's return (count the
    /// Integer mismatch, sum the temporal-numbers union, collect the
    /// list rule), a predicate slot's or the env-less battery's defers
    /// to the aggregation-placement rules — an aggregate anywhere in
    /// the operand, the arithmetic around it included (live 2026.10.2,
    /// probed 2026-12-05).
    #[test]
    fn an_aggregating_operand_follows_the_position() {
        let none = PreviewFeatures::none();
        for (expr, want) in [
            ("count(*)", "Integer"),
            ("count(n)", "Integer"),
            ("count(DISTINCT n)", "Integer"),
            ("sum(n.age)", "Float, Integer or Duration"),
            ("avg(n.age)", "Float, Integer or Duration"),
            ("percentileDisc(n.age, 0.5)", "Float or Integer"),
            ("percentileCont(n.age, 0.5)", "Float"),
            ("stDev(n.age)", "Float"),
            ("count(*) + 1", "Integer"),
            ("head([count(*)])", "Integer"),
        ] {
            assert!(
                matches!(check_in(expr, none, None, AggregateOperands::Typed), BooleanOperandCheck::NonBoolean(ty) if ty.camel_name() == want),
                "`{expr}`"
            );
        }
        // The collect aggregate is the list rule's, never the operand
        // mismatch its List return would raise.
        for expr in ["collect(n)", "collect(DISTINCT n)"] {
            assert!(
                matches!(
                    check_in(expr, none, None, AggregateOperands::Typed),
                    BooleanOperandCheck::ListCoercion
                ),
                "`{expr}`"
            );
        }
        // min/max stay undecided: the reference answers per row.
        for expr in ["min(n.age)", "max(n.age)"] {
            assert!(
                matches!(
                    check_in(expr, none, None, AggregateOperands::Typed),
                    BooleanOperandCheck::Admitted
                ),
                "`{expr}`"
            );
        }
        // A call outside its kind's arity contract carries its own
        // rejection — the percentile pair's eval-site check would
        // otherwise escape beside an absorbing constant (the fold never
        // evaluates the dead operand), and the reference answers the
        // arity error first (probed 2026-12-05).
        for (expr, sentence) in [
            (
                "percentileDisc(n.age)",
                "TypeError: percentile needs two arguments",
            ),
            (
                "percentileCont(n.age, 0.5, 1)",
                "TypeError: percentile needs two arguments",
            ),
        ] {
            assert!(
                matches!(&check_in(expr, none, None, AggregateOperands::Typed), BooleanOperandCheck::OperandMismatch(error) if error.to_string() == sentence),
                "`{expr}`"
            );
        }
        // The env-less battery defers: a bare aggregate, one in
        // arithmetic, one behind an argument-decided call, the collect
        // aggregate alike. (The scope pass's predicate slots read the
        // same deferring policy — `boolean_scope`'s stays-green test
        // exercises the slot end to end.)
        for expr in ["count(*)", "count(*) + 1", "collect(n)", "head([count(*)])"] {
            assert!(
                matches!(check(expr, none), BooleanOperandCheck::Admitted),
                "the env-less battery defers `{expr}`"
            );
        }
    }

    /// The scope environment answers for a variable: a list binding is
    /// the list rule (the coercion sentence, however the list arrived —
    /// probed 2026.10.2), a non-boolean scalar binding
    /// the operand mismatch, an entity binding the same with its own
    /// kind, and an undecided binding leaves the policy's own answers.
    /// The arm is position-independent — no aggregate is involved — so
    /// the rows read the position-blind policy and assert the single
    /// fact they check.
    #[test]
    fn a_scope_binding_answers_for_a_variable() {
        let none = PreviewFeatures::none();
        assert!(matches!(
            check_in(
                "bound",
                none,
                Some(DerivedType::Kind(StaticArgKind::List(None))),
                AggregateOperands::PlacementsOwn
            ),
            BooleanOperandCheck::ListCoercion
        ));
        for (ty, name) in [
            (DerivedType::Kind(StaticArgKind::Integer), "Integer"),
            (DerivedType::Kind(StaticArgKind::Node), "Node"),
        ] {
            assert!(
                matches!(check_in("bound", none, Some(ty.clone()), AggregateOperands::PlacementsOwn), BooleanOperandCheck::NonBoolean(found) if found.camel_name() == name),
                "a {name} binding"
            );
        }
        assert!(matches!(
            check_in(
                "bound",
                none,
                Some(DerivedType::Kind(StaticArgKind::Boolean)),
                AggregateOperands::PlacementsOwn
            ),
            BooleanOperandCheck::Admitted
        ));
        assert!(matches!(
            check_in("bound", none, None, AggregateOperands::PlacementsOwn),
            BooleanOperandCheck::Admitted
        ));
        // An unbound name never borrows another rule's answer, and the
        // binding's arithmetic keeps its type (the operators' own arms
        // carry the NOT shape: `WITH 1 AS x WHERE NOT x` is
        // `… but was Integer`, probed 2026.10.2).
        assert!(matches!(
            check_in(
                "other",
                none,
                Some(DerivedType::Kind(StaticArgKind::Integer)),
                AggregateOperands::PlacementsOwn
            ),
            BooleanOperandCheck::Admitted
        ));
        assert!(matches!(
            check_in(
                "bound + 1",
                none,
                Some(DerivedType::Kind(StaticArgKind::Integer)),
                AggregateOperands::PlacementsOwn
            ),
            BooleanOperandCheck::NonBoolean(ty) if ty.camel_name() == "Integer"
        ));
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
            BooleanOperandCheck::ListCoercion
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
            BooleanOperandCheck::ListCoercion
        ));
        assert!(matches!(
            check("[x IN coll.zip([1], [2]) | x]", on),
            BooleanOperandCheck::ListCoercion
        ));
    }
}
