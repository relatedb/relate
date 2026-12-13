//! The `||` operand rule over bindings and parameters: the reference
//! types the concatenation operator during semantic analysis wherever an
//! operand's kind is statically known — a literal, a constant
//! expression, a call's declared return, a pattern-bound entity, a
//! projected alias, or a bound parameter (checked against the operator's
//! own constraint before it runs, so a wrong-typed parameter fails even
//! on a zero-row `MATCH`).
//!
//! The rule rides the parameter-aware scope-ordered walk
//! ([`super::static_args`] supplies it — one walk, the argument-kind
//! bindings, the caller parameters and the parameter-resolution rung
//! [`super::static_resolve`] owns), which makes the planner's plan-cache
//! hit veto the rule's re-derivation home: a template hit with different
//! parameter values re-compiles exactly when this rule's verdict could
//! flip. It is the one home of the `||` operand rule — the env-less
//! battery carries none of it, because neither a binding nor a parameter
//! is decidable from operand text alone — and the pair verdict and the
//! rows it reads are relate-core's ([`relate_core::concat_pair`],
//! ADR-0919): this layer only resolves operands and renders the
//! reference's sentences.
//!
//! Every rejection is [`ErrorKind::InvalidConcatenationOperand`] — the
//! `TypeError` class the operator's operand mismatch carries on every
//! layer, compile time included — located at the offending operand
//! (ADR-0800).

use std::collections::BTreeMap;

use relate_core::{
    concat_pair, sentence_disjunction, ConcatOperand, ConcatPair, ConcatRow, ConcatSide,
    StaticArgKind, Value,
};
use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;
use relate_parser::{BinaryExpr, Expr, ExprKind};

use super::scope::shadowed_scope_kind;
use super::static_derived::PROPERTY_DOMAIN_NAME;
use super::static_derived::{derived_type_in, kind_of, DerivedType};
use super::static_literal::{at_node, is_concat_operator};
use super::static_resolve::{resolve_parameter, ResolvedArg};
use crate::ast::tree::unparen;
use crate::ident_hash::{IdentHashMap, IdentHashSet};

/// One side of a `||` node, typed by its real state: a decided operand
/// (its resolved kind and parameter provenance), the collect listing
/// over a property read (a list kind, no argument — the sentence names
/// the kind itself), a property read (the property value domain), or
/// nothing — the evaluator answers per row. The core classification
/// derives from this shape, so the admission verdict and the sentence's
/// operand cannot diverge.
enum ResolvedSide {
    Decided(ResolvedArg),
    Property,
    Undecided,
}

impl ResolvedSide {
    /// The side's classification for the core pair rule.
    fn class(&self) -> ConcatOperand {
        match self {
            Self::Decided(arg) => ConcatOperand::Decided(vec![arg.kind.clone()]),
            Self::Property => ConcatOperand::Property,
            Self::Undecided => ConcatOperand::Undecided,
        }
    }

    /// The resolved argument a decided side carries — the kind and
    /// parameter provenance the sentence reads; `None` for the property
    /// domain, the one undecided domain the sentence names.
    fn decided(&self) -> Option<&ResolvedArg> {
        match self {
            Self::Decided(arg) => Some(arg),
            _ => None,
        }
    }
}

/// The one operand resolution: a parameter reads the shared rung
/// ([`resolve_parameter`]), every other expression the derived-type
/// model's canonical kind projection over the clause's argument-kind
/// bindings — a single-member union (an arithmetic result over one
/// decided pair) is its member's kind, a multi-member union carries no
/// row — with the property value domain and its collect listing keeping
/// their own rows.
fn concat_side(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> ResolvedSide {
    if let ExprKind::Parameter(name) = &unparen(expr).kind {
        return match resolve_parameter(name, params) {
            Some(resolved) => ResolvedSide::Decided(resolved),
            None => ResolvedSide::Undecided,
        };
    }
    let env = |name: &SmallName| {
        shadowed_scope_kind(bindings, shadowed, name).map(|kind| DerivedType::Kind(kind.clone()))
    };
    match derived_type_in(expr, &env) {
        // A property read on an entity base: the property value domain —
        // any value a property can hold, never a path or an entity.
        Some(DerivedType::PropertyDomain) => ResolvedSide::Property,
        // The collect listing over a property read: a decided list kind
        // (no parameter provenance), so its sentence names the kind.
        Some(DerivedType::PropertyDomainCandidates) => {
            ResolvedSide::Decided(ResolvedArg::of_kind(StaticArgKind::List(None)))
        }
        // The canonical kind projection — a single-member union is its
        // member's kind — with the undecided constructed once.
        Some(ty) => match kind_of(ty) {
            Some(kind) => ResolvedSide::Decided(ResolvedArg::of_kind(kind)),
            None => ResolvedSide::Undecided,
        },
        None => ResolvedSide::Undecided,
    }
}

/// The row's expected-set spelling, composed from the row's accepted
/// members' UPPER names through the one sentence-disjunction join, so a
/// row change moves the sentence with it and no second table restates
/// the members.
fn spelling(row: ConcatRow) -> String {
    let accepts = row.accepts();
    sentence_disjunction(
        accepts[0].wire_name(),
        accepts[1..].iter().map(|k| k.wire_name()),
    )
}

/// One `||` node's operand rule: resolve both sides, read the core pair
/// verdict, and render its rejection — the reference's parameter
/// sentence when the offending operand is a caller parameter, the plain
/// sentence otherwise, located at the offending operand.
pub(super) fn check_concat_operands(
    binary: &BinaryExpr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    debug_assert!(is_concat_operator(binary.op));
    let left = concat_side(&binary.left, bindings, params, shadowed);
    let right = concat_side(&binary.right, bindings, params, shadowed);
    let ConcatPair::Rejects { row, side } = concat_pair(&left.class(), &right.class()) else {
        return Ok(());
    };
    let expected = spelling(row);
    // The offending operand and its resolved argument: a decided side
    // carries one (its kind and parameter provenance); a property right
    // the row's accepts set cannot hold answers the property value
    // domain itself.
    let (at, arg) = match side {
        ConcatSide::Left => (&binary.left, left.decided()),
        ConcatSide::Right => (&binary.right, right.decided()),
    };
    let err = match arg {
        None => mismatch(&expected, PROPERTY_DOMAIN_NAME),
        Some(arg) => match &arg.parameter {
            Some(name) => parameter_mismatch(name, &arg.kind.wire_name(), &expected),
            None => mismatch(&expected, &arg.kind.wire_name()),
        },
    };
    at_node(at, Err(err))
}

/// The operand-mismatch sentence: the reference's `Type mismatch:
/// expected to be <set> but was '<kind>'`, unlocated — the call site
/// locates it at the offending operand (ADR-0800).
fn mismatch(expected: &str, was: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidConcatenationOperand,
        format!("Type mismatch: expected to be {expected} but was '{was}'."),
    )
}

/// The parameter sentence: the reference's `Invalid input '<kind>' for
/// parameter: <name>. Expected to be <set>.`, unlocated.
fn parameter_mismatch(name: &str, kind: &str, expected: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidConcatenationOperand,
        format!("Invalid input '{kind}' for parameter: {name}. Expected to be {expected}."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reject(query: &str) -> EngineError {
        let stmt = relate_parser::parse(query).expect("parse");
        super::super::static_args::validate_scoped_static_arguments(&stmt, &BTreeMap::new())
            .expect_err(&format!("`{query}` must be rejected statically"))
    }

    fn accept(query: &str) {
        let stmt = relate_parser::parse(query).expect("parse");
        super::super::static_args::validate_scoped_static_arguments(&stmt, &BTreeMap::new())
            .unwrap_or_else(|err| panic!("`{query}` must pass: {err}"));
    }

    #[test]
    fn an_off_signature_left_names_the_full_signature() {
        for (query, was) in [
            ("RETURN 1 || 'a' AS x", "INTEGER"),
            ("RETURN 1 + 1 || 'a' AS x", "INTEGER"),
            ("RETURN true || 'a' AS x", "BOOLEAN"),
            ("RETURN {a: 1} || 'a' AS x", "MAP"),
            // A single-member union is its member's kind: the constant
            // fold answers Integer for the product.
            ("RETURN 2 * 3 || 'a' AS x", "INTEGER"),
        ] {
            let err = reject(query);
            assert_eq!(
                err.to_string(),
                format!(
                    "InvalidConcatenationOperand: Type mismatch: expected to be PATH, STRING or \
                     LIST but was '{was}'."
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn a_decided_left_narrows_the_right_to_its_own_kind() {
        for (query, sentence) in [
            (
                "RETURN 'a' || 3 AS x",
                "expected to be STRING but was 'INTEGER'.",
            ),
            (
                "RETURN [1] || 'a' AS x",
                "expected to be LIST but was 'STRING'.",
            ),
            (
                "RETURN [1] || true AS x",
                "expected to be LIST but was 'BOOLEAN'.",
            ),
        ] {
            let err = reject(query);
            assert_eq!(
                err.to_string(),
                format!("InvalidConcatenationOperand: Type mismatch: {sentence}"),
                "{query}"
            );
        }
    }

    #[test]
    fn valid_pairs_of_every_kind_pass() {
        accept("RETURN 'a' || 'b' AS x");
        accept("RETURN [1] || [2] AS x");
        accept("RETURN 'a' || null AS x");
        accept("RETURN null || null AS x");
        accept("RETURN [1, 'a'] || [2] AS x");
    }

    #[test]
    fn the_right_beside_a_null_left_is_judged_against_the_signature() {
        let err = reject("RETURN null || 1 AS x");
        assert!(
            err.to_string()
                .contains("expected to be PATH, STRING or LIST but was 'INTEGER'"),
            "{err}"
        );
        accept("RETURN null || 'a' AS x");
        accept("RETURN null || [1] AS x");
    }
}
