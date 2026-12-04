//! The derived result type of an expression the boolean-position policy
//! reads beyond its literal rule: a builtin call's declared return
//! ([`relate_core::static_call_return`]) and the arithmetic operators'
//! result domain over operands of decided or unknown type. Live Neo4j
//! 2026.10.1 types both during semantic analysis, so `WHERE size(n.name)`,
//! `WHERE (2.0 / 7) * toInteger('Bob')` and `WHERE null * 2` are
//! compile-time `Type mismatch: expected Boolean but was …` rejections
//! whatever the row count — the last naming the union the operator can
//! answer (`Float, Integer or Duration`).
//!
//! The arithmetic model quantifies over the closed domain {Float,
//! Integer, Duration}: an operand of unknown type (a null literal, a
//! property read, a caller parameter) stands for every member, and the
//! result is the union of every member pair's result — relate-core's one
//! operator table for the numeric pairs, this module's Duration rows for
//! the rest. What the model does not cover declines (`None`) and
//! stays the runtime's: `+` over anything but two decided scalars (it is
//! also concatenation and list append), a `-` that may be temporal
//! arithmetic, an operand outside the domain (its own operand-mismatch
//! rule, not this one), a variable (typed only by the scope-ordered
//! pass), an aggregating call, and every call whose return the core
//! table does not declare. A closed preview-gated name never reaches
//! the model: the policy's one subtree-wide name guard (the classifier
//! `boolean_position`'s) defers it to the admission gate before any
//! rule here runs, so the model is only ever handed names the catalogue
//! may list — whatever position the call sits in.

use relate_core::{temporal::TemporalKind, LiteralValueKind, StaticArgKind};
use relate_parser::{Expr, LiteralValue};

use crate::agg::is_aggregate_name;
use crate::ast::tree::unparen;

use super::static_literal::{
    is_negate_operator, is_unary_plus_operator, static_literal_type, ArithmeticOp, BOOLEAN_OR_NULL,
};

/// One member of the arithmetic domain.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArithmeticMember {
    Float,
    Integer,
    Duration,
}

impl ArithmeticMember {
    /// Every member, in the reference's union rendering order (`Float,
    /// Integer or Duration`, `Float or Duration`).
    const ALL: [Self; 3] = [Self::Float, Self::Integer, Self::Duration];

    /// The single-member domain this member is.
    const fn domain(self) -> ArithmeticDomain {
        ArithmeticDomain(match self {
            Self::Float => 1,
            Self::Integer => 1 << 1,
            Self::Duration => 1 << 2,
        })
    }

    /// The kind this member is — its sentence name and its literal kind.
    fn kind(self) -> StaticArgKind {
        match self {
            Self::Float => StaticArgKind::Float,
            Self::Integer => StaticArgKind::Integer,
            Self::Duration => StaticArgKind::Temporal(TemporalKind::Duration),
        }
    }
}

/// A non-empty subset of the arithmetic domain {Float, Integer,
/// Duration}; the bits stay inside this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ArithmeticDomain(u8);

/// Every member: the domain an operand of unknown type stands for.
const ANY: ArithmeticDomain = ArithmeticMember::Float
    .domain()
    .union(ArithmeticMember::Integer.domain())
    .union(ArithmeticMember::Duration.domain());

/// The numeric half: the domain unary `-`/`+` answer in.
const NUMBER: ArithmeticDomain = ArithmeticMember::Float
    .domain()
    .union(ArithmeticMember::Integer.domain());

impl ArithmeticDomain {
    fn contains(self, member: ArithmeticMember) -> bool {
        self.0 & member.domain().0 != 0
    }

    /// The reference's union spelling: members joined by `, `, the last by
    /// ` or `.
    fn camel_name(self) -> String {
        let names: Vec<String> = self
            .members()
            .map(|member| member.kind().camel_name())
            .collect();
        match names.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => unreachable!("an arithmetic domain is never empty"),
        }
    }

    /// The single-member domain a decided kind is, `None` outside it.
    fn of_kind(kind: &StaticArgKind) -> Option<Self> {
        ArithmeticMember::ALL
            .into_iter()
            .find(|member| member.kind() == *kind)
            .map(ArithmeticMember::domain)
    }

    /// The single-member domain a decided literal kind is.
    fn of_literal(kind: LiteralValueKind) -> Option<Self> {
        Self::of_kind(&kind.into())
    }

    /// Every member of the domain, in rendering order.
    fn members(self) -> impl Iterator<Item = ArithmeticMember> {
        ArithmeticMember::ALL
            .into_iter()
            .filter(move |member| self.contains(*member))
    }

    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The domain restricted to `mask`, `None` when nothing is left.
    fn within(self, mask: Self) -> Option<Self> {
        let bits = self.0 & mask.0;
        (bits != 0).then_some(Self(bits))
    }

    /// The decided literal kind of a single-member domain, `None` for a
    /// union or a member with no literal kind (Duration).
    fn literal_kind(self) -> Option<LiteralValueKind> {
        ArithmeticMember::ALL
            .into_iter()
            .find(|member| member.domain() == self)
            .and_then(|member| member.kind().literal_kind())
    }
}

/// A derived result type: one decided kind, or an arithmetic domain (a
/// union when it has several members).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DerivedType {
    Kind(StaticArgKind),
    Arithmetic(ArithmeticDomain),
}

impl DerivedType {
    /// Whether a value of this type may be a boolean (or null): the
    /// boolean position admits it.
    pub(super) fn may_be_boolean(&self) -> bool {
        self.literal_kind()
            .is_some_and(|kind| BOOLEAN_OR_NULL.contains(&kind))
    }

    /// The type's name in the reference's sentence.
    /// A literal kind renders its literal name (`List`, the literal
    /// rule's pinned spelling, never the element-decorated `List<T>`);
    /// every other kind and union its own.
    pub(super) fn camel_name(&self) -> String {
        match self {
            Self::Kind(kind) => kind
                .literal_kind()
                .map_or_else(|| kind.camel_name(), |literal| literal.camel_name().into()),
            Self::Arithmetic(domain) => domain.camel_name(),
        }
    }

    fn domain(&self) -> Option<ArithmeticDomain> {
        match self {
            Self::Kind(kind) => ArithmeticDomain::of_kind(kind),
            Self::Arithmetic(domain) => Some(*domain),
        }
    }

    pub(super) fn literal_kind(&self) -> Option<LiteralValueKind> {
        match self {
            Self::Kind(kind) => kind.literal_kind(),
            Self::Arithmetic(domain) => domain.literal_kind(),
        }
    }
}

/// The derived result type of `expr`, or `None` when the model declines
/// (the module header lists what it covers). Paren-transparent.
pub(super) fn derived_type(expr: &Expr) -> Option<DerivedType> {
    let expr = unparen(expr);
    match expr {
        // An aggregating call declines: in a predicate root its own
        // rejection (an aggregation in WHERE) is the reference engine's
        // first answer, and the aggregation pass owns it. So does a call
        // with an argument count its own contracts refuse.
        Expr::FunctionCall(call) => {
            let name = call.name.with_str(str::to_ascii_lowercase);
            if is_aggregate_name(&name) || !judges_arity(&name, call.args.len()) {
                return None;
            }
            relate_core::static_call_return(&name).map(DerivedType::Kind)
        }
        Expr::Unary(unary) if is_negate_operator(unary.op) || is_unary_plus_operator(unary.op) => {
            operand_domain(&unary.expr)?
                .within(NUMBER)
                .map(DerivedType::Arithmetic)
        }
        // The one operator dispatch: an arithmetic operator is
        // [`ArithmeticOp`]'s, every other binary operator (the boolean
        // ones) the literal lattice's.
        Expr::Binary(binary) => match ArithmeticOp::of(binary.op) {
            Some(op) => arithmetic_type(op, binary.op, &binary.left, &binary.right),
            None => literal_type(expr),
        },
        _ => literal_type(expr),
    }
}

/// The literal lattice's answer, as a derived kind.
fn literal_type(expr: &Expr) -> Option<DerivedType> {
    static_literal_type(expr).map(|kind| DerivedType::Kind(kind.into()))
}

/// Whether a call's argument count is one the call's own contracts admit
/// — the statically-typed input table's and the arity table's — so an
/// ill-formed call declines and its own arity rejection (the reference
/// engine's first answer) stays the caller's, never masked by the
/// boolean position its declared return would fail.
pub(super) fn judges_arity(name: &str, count: usize) -> bool {
    relate_core::static_input_signature(name).is_none_or(|signature| signature.judges_count(count))
        && relate_core::builtin_arity(name)
            .is_none_or(|contract| contract.violation(count).is_none())
}

/// The domain an arithmetic operand ranges over: every member for an
/// operand of unknown type, its own domain for a decided one, `None` for a
/// decided type outside the domain or a shape the model declines.
fn operand_domain(operand: &Expr) -> Option<ArithmeticDomain> {
    match unparen(operand) {
        Expr::Literal(LiteralValue::Null) | Expr::Property(_) => Some(ANY),
        Expr::Parameter(name) if relate_core::auto_literal(name).is_none() => Some(ANY),
        other => derived_type(other)?.domain(),
    }
}

/// The result type of an arithmetic operator over two operands — one
/// dispatch over [`ArithmeticOp`]. `+` also concatenates and appends, so
/// only two decided scalars give it a decided result (relate-core's one
/// operator table answers it). Every other operator quantifies over the
/// operands' domains: the union of each member pair's result, the numeric
/// pairs answered by the same core table and the Duration pairs by
/// [`duration_result`]. `None` when no pair has a result, or when a `-`
/// may be the temporal arithmetic outside the domain (an unknown left
/// operand beside a right operand that may be a duration).
fn arithmetic_type(
    op: ArithmeticOp,
    op_text: &str,
    left: &Expr,
    right: &Expr,
) -> Option<DerivedType> {
    if op == ArithmeticOp::Add {
        let left = derived_type(left)?.literal_kind()?;
        let right = derived_type(right)?.literal_kind()?;
        return relate_core::binary_operator_kind(op_text, Some(left), Some(right))
            .map(|kind| DerivedType::Kind(kind.into()));
    }
    let left = operand_domain(left)?;
    let right = operand_domain(right)?;
    if op == ArithmeticOp::Subtract && left == ANY && right.contains(ArithmeticMember::Duration) {
        return None;
    }
    left.members()
        .flat_map(|l| right.members().map(move |r| (l, r)))
        .filter_map(|(l, r)| member_result(op, op_text, l, r))
        .reduce(ArithmeticDomain::union)
        .map(DerivedType::Arithmetic)
}

/// One member pair's result, total over the member set: two numeric
/// members through relate-core's operator table, a pair with a Duration
/// through [`duration_result`].
fn member_result(
    op: ArithmeticOp,
    op_text: &str,
    left: ArithmeticMember,
    right: ArithmeticMember,
) -> Option<ArithmeticDomain> {
    use ArithmeticMember::{Duration, Float, Integer};
    match (left, right) {
        (Float | Integer, Float | Integer) => relate_core::binary_operator_kind(
            op_text,
            left.kind().literal_kind(),
            right.kind().literal_kind(),
        )
        .and_then(ArithmeticDomain::of_literal),
        (Duration, _) | (_, Duration) => duration_result(op, left, right),
    }
}

/// The Duration rows of the arithmetic result policy — the one part the
/// core literal table does not carry: a duration scaled by a number on
/// either side (`*`), divided by a number (`/`), or minus a duration
/// (`-`) is a Duration.
fn duration_result(
    op: ArithmeticOp,
    left: ArithmeticMember,
    right: ArithmeticMember,
) -> Option<ArithmeticDomain> {
    let duration = ArithmeticMember::Duration;
    let (left, right) = (left == duration, right == duration);
    let result = match op {
        ArithmeticOp::Multiply => left != right,
        ArithmeticOp::Divide => left && !right,
        ArithmeticOp::Subtract => left && right,
        ArithmeticOp::Add | ArithmeticOp::Modulo | ArithmeticOp::Power => false,
    };
    result.then_some(duration.domain())
}

#[cfg(test)]
mod tests {
    use super::super::static_types::{parse_and_check_static_ops, static_rejection};
    use super::*;
    use crate::ast::tree::tests::return_expr_of;

    fn name_of(expr: &str) -> Option<String> {
        derived_type(&return_expr_of(&format!("RETURN {expr} AS v"))).map(|ty| ty.camel_name())
    }

    /// Each row's expected name is the reference engine's sentence type
    /// (probed live, 2026.10.1, `WHERE <expr>`).
    #[test]
    fn derived_types_name_the_reference_types() {
        for (expr, expected) in [
            ("size('a')", "Integer"),
            ("toInteger('Bob')", "Integer"),
            ("toFloat(1)", "Float"),
            ("toString(1)", "String"),
            ("point({x: 1, y: 1})", "Point"),
            ("(2.0 / 7) * toInteger('Bob')", "Float"),
            ("null * 2", "Float, Integer or Duration"),
            ("2 * null", "Float, Integer or Duration"),
            ("null * 2.0", "Float or Duration"),
            ("null / 2", "Float, Integer or Duration"),
            ("2 / null", "Float or Integer"),
            ("2.0 / null", "Float"),
            ("null - 2", "Float or Integer"),
            ("null - 2.0", "Float"),
            ("null % 2", "Float or Integer"),
            ("null ^ 2", "Float"),
            ("n.x * n.y", "Float, Integer or Duration"),
            ("n.x / n.y", "Float, Integer or Duration"),
            ("n.x % n.y", "Float or Integer"),
            ("$p * 2", "Float, Integer or Duration"),
            ("-n.x", "Float or Integer"),
            ("+n.x", "Float or Integer"),
            ("-size('a')", "Integer"),
            ("size('a') + 1", "Integer"),
            ("size('a') + 'x'", "String"),
            ("size('a') * 1.5", "Float"),
            ("1 + 1", "Integer"),
            ("1 / 2", "Integer"),
            ("2 ^ 2", "Float"),
            ("null * duration('P1D')", "Duration"),
            ("duration('P1D') / 2", "Duration"),
            ("size('a') * duration('P1D')", "Duration"),
        ] {
            assert_eq!(name_of(expr).as_deref(), Some(expected), "`{expr}`");
        }
    }

    /// The shapes the model declines: the reference accepts the first
    /// group statically, and the rest are outside the model (another
    /// rule's or the runtime's).
    #[test]
    fn undecided_shapes_decline() {
        for expr in [
            "n.name",
            "timestamp()",
            "null + 2",
            "n.x + 1",
            "null + 'a'",
            "x * 2",
            "n.x - n.y",
            "n.x - duration('P1D')",
            "'a' * 2",
            "true * 2",
            "null * date()",
            "-duration('P1D')",
            "toUpper(n.x) * 2",
            "nosuch() * 2",
            "count(n)",
            "count(n) * 2",
        ] {
            assert_eq!(name_of(expr), None, "`{expr}`");
        }
    }

    /// The boolean positions read the rule: the predicate roots (`MATCH`,
    /// `WITH`, `CALL … YIELD` `WHERE`) and the boolean operators'
    /// operands, each rejecting at compile time with the reference
    /// engine's sentence (its source position aside).
    #[test]
    fn boolean_positions_reject_a_derived_non_boolean_type() {
        for (query, kind) in [
            (
                "MATCH (n:Person {name: 'nobody'}) WHERE size(n.name) RETURN n",
                "Integer",
            ),
            ("MATCH (n:Movie) WHERE toInteger('Bob') RETURN n", "Integer"),
            (
                "MATCH (n:Movie) WHERE (2.0 / 7) * toInteger('Bob') RETURN n",
                "Float",
            ),
            (
                "MATCH (n:Movie) WHERE null * 2 RETURN n",
                "Float, Integer or Duration",
            ),
            ("MATCH (n:Movie) WHERE 1 + 1 RETURN n", "Integer"),
            ("MATCH (n:Movie) WHERE -(1 + 1) RETURN n", "Integer"),
            ("MATCH (n:Movie) WHERE 'x' + 1 RETURN n", "String"),
            ("MATCH (n:Movie) WHERE e() RETURN n", "Float"),
            (
                "MATCH (n:Movie) WHERE point({x: 1, y: 1}) RETURN n",
                "Point",
            ),
            ("MATCH (n:Movie) WHERE n.x - 1 RETURN n", "Float or Integer"),
            ("WITH 1 AS x WHERE size('a') RETURN x", "Integer"),
            (
                "CALL db.labels() YIELD label WHERE size(label) RETURN label",
                "Integer",
            ),
            ("MATCH (n:Movie) WHERE NOT size('a') RETURN n", "Integer"),
            (
                "MATCH (n:Movie) WHERE true AND size('a') RETURN n",
                "Integer",
            ),
            (
                "MATCH (n:Movie) WHERE size('a') OR true RETURN n",
                "Integer",
            ),
            ("RETURN size('a') XOR false AS c", "Integer"),
            (
                "MATCH (n:Movie) WHERE true OR n.x * 2 RETURN n",
                "Float, Integer or Duration",
            ),
            (
                "RETURN null * 2 AND true AS c",
                "Float, Integer or Duration",
            ),
        ] {
            let err = static_rejection(query, relate_error::ErrorKind::InvalidArgumentType);
            assert_eq!(
                err.to_string(),
                format!("InvalidArgumentType: Type mismatch: expected Boolean but was {kind}"),
                "`{query}`"
            );
        }
    }

    /// The controls: genuinely boolean predicates, the shapes the
    /// reference engine accepts statically, and a bare literal root,
    /// which stays the planner's own rejection.
    #[test]
    fn boolean_and_undecided_predicates_keep_their_answers() {
        for query in [
            "MATCH (n:Movie) WHERE n.name IS NOT NULL RETURN n",
            "MATCH (n:Movie) WHERE true RETURN n",
            "MATCH (n:Movie) WHERE size(n.name) > 0 RETURN n",
            "MATCH (n:Movie) WHERE toInteger('1') = 1 RETURN n",
            "MATCH (n:Movie) WHERE size(n.name) IN [1] RETURN n",
            "MATCH (n:Movie) WHERE toBoolean('x') AND true RETURN n",
            "MATCH (n:Movie) WHERE n.name RETURN n",
            "MATCH (n:Movie) WHERE timestamp() RETURN n",
            "MATCH (n:Movie) WHERE null + 2 RETURN n",
            "MATCH (n:Movie) WHERE n.x + 1 RETURN n",
            "MATCH (n:Person {name: 'nobody'}) WHERE reverse(1) IN ['x'] RETURN n",
            "MATCH (n:Movie) WHERE 1 RETURN n",
            "MATCH (n:Movie) WHERE -1 RETURN n",
            "RETURN size('a') AS c",
            "RETURN null * 2 AS c",
        ] {
            assert!(
                parse_and_check_static_ops(query).is_ok(),
                "`{query}` must not be rejected by the static pass"
            );
        }
    }

    #[test]
    fn boolean_types_are_admitted() {
        for expr in ["toBoolean('x')", "1 = 1", "NOT true", "null"] {
            let ty =
                derived_type(&return_expr_of(&format!("RETURN {expr} AS v"))).expect("decided");
            assert!(ty.may_be_boolean(), "`{expr}`");
        }
    }
}
