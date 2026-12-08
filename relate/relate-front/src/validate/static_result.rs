//! The derived result type of an expression the boolean-position policy
//! reads beyond its literal rule: a builtin call's declared return
//! ([`relate_core::static_call_return`]) or argument-decided return
//! (`head()`/`last()`'s element, `coalesce()`'s union), an aggregating
//! call's kind-decided return ([`aggregate_return`]), a subscript over a
//! uniformly typed list (its element, or for a slice the list), the arithmetic
//! operators' result domain over operands of decided or unknown type, and
//! a scope binding's carried type ([`derived_type_in`]'s environment).
//! Live Neo4j 2026.10.2 types all of these during semantic analysis, so
//! `WHERE size(n.name)`, `WHERE (2.0 / 7) * toInteger('Bob')` and
//! `WHERE null * 2` are compile-time `Type mismatch: expected Boolean but
//! was …` rejections whatever the row count — the last naming the union
//! the operator can answer (`Float, Integer or Duration`).
//!
//! The type lattice quantifies over the ten scalar members {Float,
//! Integer, String, Duration, Date, Time, LocalTime, LocalDateTime,
//! DateTime, Boolean} ([`TypeMember`]): an operand of unknown type (a
//! null literal, a property read, a caller parameter) stands for every
//! member, and an arithmetic result is the union of every member pair's
//! result — relate-core's one operator table for the numeric pairs, this
//! module's pair rows for the rest. The subtraction rows are total over
//! the temporal family (probed 2026.10.2): a duration minus a duration,
//! and an instant minus a duration, are the only temporal pairs, so
//! `n.x - n.y` answers the eight-kind union `Float, Integer, Duration,
//! Date, Time, LocalTime, LocalDateTime or DateTime` — never a boolean.
//! What the model does not cover declines (`None`) and stays the
//! runtime's: `+` over anything but two decided scalars (it is also
//! concatenation and list append), the `min`/`max` aggregates (the
//! reference answers them per row, so their return is undecided), a
//! call whose return the core table does not declare and whose
//! arguments do not decide, and every binding the environment does not
//! carry. A closed
//! preview-gated name never reaches the model: the policy's one
//! subtree-wide name guard (the classifier `boolean_position`'s) defers
//! it to the admission gate before any rule here runs, so the model is
//! only ever handed names the catalogue may list — whatever position the
//! call sits in.
//!
//! An arithmetic operand whose type is decided and admits no valid pair
//! is its own rejection — the reference's operand error
//! ([`arithmetic_operand_mismatch`]: `WHERE 'a' * 2` is `Type mismatch:
//! expected Float, Integer or Duration but was String`), which the
//! boolean-position policy surfaces ahead of its own mismatch sentence.
//! The rule's shape is the reference's own asymmetry (probed 2026.10.2):
//! the left operand is judged against the operator's full operand
//! signature, the right against the left's resolved domain — `date() - 2`
//! names `Duration` (the right an instant admits), `size('a') -
//! duration('P1D')` names `Float or Integer` (the right a number
//! admits), while `'a' - 2` names the eight-kind left signature. `+`
//! and the unary signs carry no operand rule here: `+` also concatenates
//! and appends (its decided-operand mismatch keeps the runtime's
//! answer), and the unary-minus temporal rule is
//! [`super::static_literal::reject_temporal_operand`]'s.

use std::num::NonZeroU16;

use relate_core::{temporal::TemporalKind, LiteralValueKind, StaticArgKind};
use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;
use relate_parser::{Expr, ExprKind, LiteralValue};

use crate::agg::{aggregate_kind, misshapen_aggregate, AggregateKind};
use crate::ast::tree::unparen;

use super::static_literal::{
    is_negate_operator, is_unary_plus_operator, static_literal_type, ArithmeticOp, BOOLEAN_OR_NULL,
};

/// One member of the type lattice the boolean-position policy unions
/// over — the scalar kinds the reference's semantic analysis names in a
/// mismatch sentence, in its own union-rendering order (probed
/// 2026.10.2: `Float, Integer, Duration, Date, Time, LocalTime,
/// LocalDateTime or DateTime`, `Integer or String`, `String or
/// Duration`). Boolean is a member so a `coalesce()` union can carry it
/// (and admit through it); the kinds outside the lattice — a list, a
/// map, an entity, a point — never pair validly with an arithmetic
/// operator, and a decided one is the operand error's to name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeMember {
    Float,
    Integer,
    String,
    Duration,
    Date,
    Time,
    LocalTime,
    LocalDateTime,
    DateTime,
    Boolean,
}

impl TypeMember {
    /// Every member, in the rendering order.
    const ALL: [Self; 10] = [
        Self::Float,
        Self::Integer,
        Self::String,
        Self::Duration,
        Self::Date,
        Self::Time,
        Self::LocalTime,
        Self::LocalDateTime,
        Self::DateTime,
        Self::Boolean,
    ];

    /// The single-member union this member is.
    const fn domain(self) -> TypeUnion {
        TypeUnion::of_bits(match self {
            Self::Float => 1,
            Self::Integer => 1 << 1,
            Self::String => 1 << 2,
            Self::Duration => 1 << 3,
            Self::Date => 1 << 4,
            Self::Time => 1 << 5,
            Self::LocalTime => 1 << 6,
            Self::LocalDateTime => 1 << 7,
            Self::DateTime => 1 << 8,
            Self::Boolean => 1 << 9,
        })
    }

    /// The kind this member is — its sentence name and its literal kind.
    fn kind(self) -> StaticArgKind {
        match self {
            Self::Float => StaticArgKind::Float,
            Self::Integer => StaticArgKind::Integer,
            Self::String => StaticArgKind::String,
            Self::Duration => StaticArgKind::Temporal(TemporalKind::Duration),
            Self::Date => StaticArgKind::Temporal(TemporalKind::Date),
            Self::Time => StaticArgKind::Temporal(TemporalKind::Time),
            Self::LocalTime => StaticArgKind::Temporal(TemporalKind::LocalTime),
            Self::LocalDateTime => StaticArgKind::Temporal(TemporalKind::LocalDateTime),
            Self::DateTime => StaticArgKind::Temporal(TemporalKind::DateTime),
            Self::Boolean => StaticArgKind::Boolean,
        }
    }

    /// The member a decided in-lattice kind is, `None` for the kinds
    /// outside the lattice (a list, a map, an entity, a point, null).
    fn of_kind(kind: &StaticArgKind) -> Option<Self> {
        Some(match kind {
            StaticArgKind::Float => Self::Float,
            StaticArgKind::Integer => Self::Integer,
            StaticArgKind::String => Self::String,
            StaticArgKind::Boolean => Self::Boolean,
            StaticArgKind::Temporal(TemporalKind::Duration) => Self::Duration,
            StaticArgKind::Temporal(TemporalKind::Date) => Self::Date,
            StaticArgKind::Temporal(TemporalKind::Time) => Self::Time,
            StaticArgKind::Temporal(TemporalKind::LocalTime) => Self::LocalTime,
            StaticArgKind::Temporal(TemporalKind::LocalDateTime) => Self::LocalDateTime,
            StaticArgKind::Temporal(TemporalKind::DateTime) => Self::DateTime,
            _ => return None,
        })
    }
}

/// A non-empty subset of the type lattice — the non-zero bits are the
/// invariant, type-level ([`NonZeroU16`]), so [`TypeUnion::camel_name`]
/// cannot meet an empty union. Every constructor routes through the
/// total producer [`TypeUnion::of_bits`] (the member-set fold
/// [`TypeUnion::from_members`] included); [`TypeUnion::within`] is the
/// one fallible intersection beside it, `None` for the empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TypeUnion(NonZeroU16);

/// Every member: the union an operand of unknown type stands for —
/// derived from the one member list, never re-spelled.
const ANY: TypeUnion = TypeUnion::from_members(&TypeMember::ALL);

/// The numeric half: the domain unary `-`/`+` answer in.
const NUMBER: TypeUnion = TypeUnion::from_members(&[TypeMember::Float, TypeMember::Integer]);

/// The temporal-numbers union: the domain `sum()`/`avg()` answer in (the
/// reference's own spelling: `Float, Integer or Duration`).
const NUMBER_OR_DURATION: TypeUnion =
    TypeUnion::from_members(&[TypeMember::Float, TypeMember::Integer, TypeMember::Duration]);

/// An aggregating call's derived return, by kind (live 2026.10.2, probed
/// 2026-12-05 over the reference's legacy message family): `count` an
/// Integer, `sum`/`avg` the temporal-numbers union, `collect` a list of
/// its argument's decided kind (`collect(1)` is `List<Integer>`, an
/// undecided or null argument the element-less `List<T>` — live
/// 2026.10.1, ADR-0789), `stDev`/`stDevP`/`percentileCont` a Float,
/// `percentileDisc` the numeric union — and `min`/`max` undecided: the
/// reference answers `min(x) OR true` per row, never rejecting, so the
/// model declines and the runtime keeps its answer. The kinds derive
/// from the IR contracts table ([`crate::agg::aggregate_kind`]), so a
/// future aggregate fails to compile here until its return is decided.
fn aggregate_return(kind: AggregateKind, args: &[Expr], env: TypeEnv<'_>) -> Option<DerivedType> {
    match kind {
        AggregateKind::Count => Some(DerivedType::Kind(StaticArgKind::Integer)),
        AggregateKind::Sum | AggregateKind::Avg => Some(DerivedType::Union(NUMBER_OR_DURATION)),
        AggregateKind::Collect => {
            let element = match args {
                [arg] => derived_type_in(arg, env).and_then(kind_of),
                _ => None,
            };
            Some(DerivedType::Kind(StaticArgKind::collect_of(element)))
        }
        AggregateKind::StDev | AggregateKind::StDevP | AggregateKind::PercentileCont => {
            Some(DerivedType::Kind(StaticArgKind::Float))
        }
        AggregateKind::PercentileDisc => Some(DerivedType::Union(NUMBER)),
        // `min`/`max` stay undecided: the reference answers per row.
        AggregateKind::Min | AggregateKind::Max => None,
    }
}

impl TypeUnion {
    /// The union of a non-empty bit set — the total producer every
    /// constructor goes through; an empty set is a type error the
    /// compiler answers, so the invariant holds by construction.
    const fn of_bits(bits: u16) -> Self {
        match NonZeroU16::new(bits) {
            Some(bits) => Self(bits),
            None => panic!("a type union is never empty"),
        }
    }

    /// The union of every listed member's domain.
    const fn from_members(members: &[TypeMember]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < members.len() {
            bits |= members[i].domain().0.get();
            i += 1;
        }
        Self::of_bits(bits)
    }

    fn contains(self, member: TypeMember) -> bool {
        self.0.get() & member.domain().0.get() != 0
    }

    /// The reference's union spelling: members joined by `, `, the last
    /// by ` or ` — the rendering order [`TypeMember::ALL`] pins.
    fn camel_name(self) -> String {
        let names: Vec<String> = self
            .members()
            .map(|member| member.kind().camel_name())
            .collect();
        match names.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => unreachable!("a type union is never empty"),
        }
    }

    /// Every member of the union, in rendering order.
    fn members(self) -> impl Iterator<Item = TypeMember> {
        TypeMember::ALL
            .into_iter()
            .filter(move |member| self.contains(*member))
    }

    /// The single-member union a decided in-lattice kind is, `None`
    /// outside the lattice.
    fn of_kind(kind: &StaticArgKind) -> Option<Self> {
        TypeMember::of_kind(kind).map(TypeMember::domain)
    }

    /// The single-member union a decided literal kind is.
    fn of_literal(kind: LiteralValueKind) -> Option<Self> {
        Self::of_kind(&kind.into())
    }

    const fn union(self, other: Self) -> Self {
        Self::of_bits(self.0.get() | other.0.get())
    }

    /// The union restricted to `mask`, `None` when nothing is left —
    /// the one fallible intersection beside the total producer.
    fn within(self, mask: Self) -> Option<Self> {
        let bits = self.0.get() & mask.0.get();
        NonZeroU16::new(bits).map(Self)
    }

    /// The decided literal kind of a single-member union, `None` for a
    /// union or a member with no literal kind (every temporal).
    fn literal_kind(self) -> Option<LiteralValueKind> {
        let member = self.members().next()?;
        (self == member.domain())
            .then(|| member.kind().literal_kind())
            .flatten()
    }
}

/// A derived result type: one decided kind, or a union of lattice
/// members (an arithmetic result, a `coalesce()` fold).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DerivedType {
    Kind(StaticArgKind),
    Union(TypeUnion),
    /// A `LOAD CSV WITH HEADERS` row: a map whose every value is a
    /// String (or null for a missing column). It reads as a plain Map
    /// everywhere a map reads, and a static `row.name` property read
    /// off it derives String — the reference types the field during
    /// semantic analysis (`1 / row.name` is the compile-time mismatch
    /// naming String).
    CsvRow,
}

impl DerivedType {
    /// Whether a value of this type may be a boolean (or null): the
    /// boolean position admits it. The one literal-kind table
    /// ([`BOOLEAN_OR_NULL`]) answers the decided kinds — null and
    /// boolean included — and a union admits only through its Boolean
    /// member (no union carries Null: the coalesce fold returns the
    /// undecided answer instead, so three-valued logic never reaches
    /// here).
    pub(super) fn may_be_boolean(&self) -> bool {
        match self {
            Self::Kind(kind) => kind
                .literal_kind()
                .is_some_and(|kind| BOOLEAN_OR_NULL.contains(&kind)),
            Self::Union(union) => union.contains(TypeMember::Boolean),
            Self::CsvRow => false,
        }
    }

    /// The type's name in the reference's sentence. A literal kind
    /// renders its literal name (`List`, the literal rule's pinned
    /// spelling, never the element-decorated `List<T>`); every other
    /// kind and union its own.
    pub(super) fn camel_name(&self) -> String {
        match self {
            Self::Kind(kind) => kind
                .literal_kind()
                .map_or_else(|| kind.camel_name(), |literal| literal.camel_name().into()),
            Self::Union(union) => union.camel_name(),
            Self::CsvRow => LiteralValueKind::Map.camel_name().into(),
        }
    }

    pub(super) fn literal_kind(&self) -> Option<LiteralValueKind> {
        match self {
            Self::Kind(kind) => kind.literal_kind(),
            Self::Union(union) => union.literal_kind(),
            Self::CsvRow => Some(LiteralValueKind::Map),
        }
    }
}

/// The scope environment a derived type resolves bindings through: the
/// clause-ordered pass's carried types (a `WITH` projection's, an
/// `UNWIND` element's, a pattern binding's). The env-less readers pass
/// [`derived_type`]'s empty one.
pub(super) type TypeEnv<'a> = &'a dyn Fn(&SmallName) -> Option<DerivedType>;

/// The derived result type of `expr`, or `None` when the model declines
/// (the module header lists what it covers). Paren-transparent. The
/// env-less twin the tests drive; every production reader holds a scope
/// environment and reads [`derived_type_in`].
#[cfg(test)]
pub(super) fn derived_type(expr: &Expr) -> Option<DerivedType> {
    derived_type_in(expr, &|_| None)
}

/// [`derived_type`] with a scope environment: a variable reads its
/// binding's carried type, and every operator fold resolves its operands
/// through the same environment.
pub(super) fn derived_type_in(expr: &Expr, env: TypeEnv<'_>) -> Option<DerivedType> {
    let expr = unparen(expr);
    match &expr.kind {
        // An aggregating call carries its kind's own return
        // ([`aggregate_return`]): a projection item's boolean operands are
        // typed by it (live 2026.10.2), while every position the
        // aggregation-placement rules own never asks — the classifier's
        // position guard declines aggregate-bearing operands there before
        // this model answers. A call outside its kind's arity contract
        // still declines: the reference types bottom-up, so the call's
        // own arity rejection is the first answer (live: a short-handed
        // `percentileDisc` answers `Insufficient parameters for
        // function 'percentileDisc'`, never the boolean mismatch) — the
        // single-input contracts' rejections fire before this pass, and
        // the percentile pair's after it, so the one guard covers both.
        // A non-aggregating call with an argument count its own
        // contracts refuse declines the same way.
        ExprKind::FunctionCall(call) => {
            let name = call.name.with_str(str::to_ascii_lowercase);
            if let Some(kind) = aggregate_kind(&name) {
                if misshapen_aggregate(call).is_some() {
                    return None;
                }
                return aggregate_return(kind, &call.args, env);
            }
            if !judges_arity(&name, call.args.len()) {
                return None;
            }
            call_return_type(&name, &call.args, env)
        }
        // `count(*)`: the star spelling of `count`'s kind-keyed return —
        // the same row the call arm reads, so count's Integer is decided
        // once.
        ExprKind::CountStar => aggregate_return(AggregateKind::Count, &[], env),
        ExprKind::Variable(name) => env(name),
        // A static field read off a LOAD CSV row: every value of the row
        // is a String, so the read derives String. Any other property
        // read stays undecided.
        ExprKind::Property(access)
            if access.key_expr.is_none()
                && matches!(&unparen(&access.expr).kind,
                    ExprKind::Variable(name) if env(name) == Some(DerivedType::CsvRow)
                ) =>
        {
            Some(DerivedType::Kind(StaticArgKind::String))
        }
        // A plan-cache placeholder (ADR-0503) carries its replaced
        // value's full kind — a list keeps its element decoration, as
        // the literal it stands for does; a caller's parameter falls to
        // the literal lattice, which declines it.
        ExprKind::Parameter(name) => match relate_core::auto_literal(name) {
            Some(value) => Some(DerivedType::Kind(StaticArgKind::of_literal_value(&value))),
            None => literal_type(expr),
        },
        // A subscript over a list of decided uniform element kind (the
        // one fold `element_type` spells): an index reads the element, a
        // slice the list itself — live 2026.10.1 types both whatever the
        // index (`['a'][5] * 2` names String; ADR-0789). A map base, a
        // heterogeneous list or an undecided one declines.
        ExprKind::Subscript(sub) => {
            let element = element_type(&sub.expr, env)?;
            Some(DerivedType::Kind(if sub.slice {
                StaticArgKind::List(Some(element))
            } else {
                *element
            }))
        }
        // A list literal's derived kind carries its uniform element
        // (the one fold `element_type` spells) — a heterogeneous or
        // empty list stays element-less, exactly as its operand-lattice
        // twin does.
        ExprKind::List(_) => Some(DerivedType::Kind(StaticArgKind::List(element_type(
            expr, env,
        )))),
        ExprKind::Unary(unary)
            if is_negate_operator(unary.op) || is_unary_plus_operator(unary.op) =>
        {
            operand_type(&unary.expr, env)
                .domain()?
                .within(NUMBER)
                .map(DerivedType::Union)
        }
        // The one operator dispatch: an arithmetic operator is
        // [`ArithmeticOp`]'s, every other binary operator (the boolean
        // ones) the literal lattice's.
        ExprKind::Binary(binary) => match ArithmeticOp::of(binary.op) {
            Some(op) => arithmetic_type(op, &binary.left, &binary.right, env),
            None => literal_type(expr),
        },
        _ => literal_type(expr),
    }
}

/// A call's derived return: the argument-decided half this module owns
/// (`head()`/`last()`'s element, `coalesce()`'s union — live 2026.10.2
/// types both during semantic analysis) over relate-core's name-alone
/// table.
fn call_return_type(name: &str, args: &[Expr], env: TypeEnv<'_>) -> Option<DerivedType> {
    // `head()`/`last()`: the one list argument's uniform element kind —
    // a heterogeneous list, an undecided element or a non-list argument
    // leaves the return undecided (live answers `head([1, 'a'])` per
    // row).
    if relate_core::returns_list_element(name) {
        let [list] = args else {
            return None;
        };
        return element_type(list, env).map(|kind| DerivedType::Kind(*kind));
    }
    // `coalesce()`: the union of every argument's decided type. An
    // undecided argument, a null one (the result may be null, and null
    // is boolean-compatible), a boolean one, or a kind outside the
    // lattice (live answers `coalesce([1], 2)` per row) leaves the
    // return undecided-or-admitted.
    if name == "coalesce" {
        let mut union = None;
        for arg in args {
            match derived_type_in(arg, env)? {
                DerivedType::Kind(kind @ (StaticArgKind::Null | StaticArgKind::Boolean)) => {
                    return Some(DerivedType::Kind(kind));
                }
                DerivedType::Kind(kind) => {
                    let member = TypeUnion::of_kind(&kind)?;
                    union = Some(union.map_or(member, |union: TypeUnion| union.union(member)));
                }
                DerivedType::Union(members) => {
                    if members.contains(TypeMember::Boolean) {
                        return Some(DerivedType::Kind(StaticArgKind::Boolean));
                    }
                    union = Some(union.map_or(members, |union: TypeUnion| union.union(members)));
                }
                // A whole LOAD CSV row is a map, outside the lattice.
                DerivedType::CsvRow => return None,
            }
        }
        return union.map(DerivedType::Union);
    }
    relate_core::static_call_return(name).map(DerivedType::Kind)
}

/// The uniform element type of a list expression: a list literal's
/// items (through the one uniform-element fold, relate-core's), a
/// plan-cache placeholder's replaced list value (the value's kind
/// decorates the elements, where the literal-kind lattice does not),
/// or a decided list kind's element payload. `None` for every other
/// shape — a heterogeneous, empty or undecided list carries no element
/// type.
pub(super) fn element_type(list: &Expr, env: TypeEnv<'_>) -> Option<Box<StaticArgKind>> {
    match &unparen(list).kind {
        ExprKind::List(items) => StaticArgKind::uniform_element(
            items
                .iter()
                .map(|item| derived_type_in(item, env).and_then(kind_of)),
        ),
        _ => kind_of(derived_type_in(list, env)?).and_then(|kind| match kind {
            StaticArgKind::List(element) => element,
            _ => None,
        }),
    }
}

/// The decided kind of a derived type, `None` for a union (a union is
/// not one kind).
fn kind_of(ty: DerivedType) -> Option<StaticArgKind> {
    match ty {
        DerivedType::Kind(kind) => Some(kind),
        DerivedType::Union(_) => None,
        DerivedType::CsvRow => Some(StaticArgKind::Map),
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

/// One arithmetic operand's resolved type: unknown-but-quantifiable
/// (every member — a null literal, a property read, an unbound caller
/// parameter), a decided union of lattice members, a decided kind
/// outside the lattice (carried for the operand error's sentence), or
/// undecided — an expression whose type no rule knows, which declines
/// the arithmetic (no result type) without violating any operand
/// signature (the reference's own split: `timestamp() - date()` still
/// names the right operand's mismatch, `timestamp() * 2` still answers
/// no rows, probed 2026.10.2).
enum OperandType {
    Any,
    Members(TypeUnion),
    Outside(StaticArgKind),
    Undecided,
}

impl OperandType {
    /// The operand's domain for a pair fold: every member for an
    /// unknown operand, the decided union, `None` outside the lattice
    /// (no pair applies — the operand error names the kind instead) and
    /// for an undecided operand (the arithmetic declines).
    fn domain(&self) -> Option<TypeUnion> {
        match self {
            Self::Any => Some(ANY),
            Self::Members(members) => Some(*members),
            Self::Outside(_) | Self::Undecided => None,
        }
    }
}

/// The one operand resolution every arithmetic rule reads: the null
/// literal, a property read and an unbound caller parameter stand for
/// every member; every other expression reads its derived type — a
/// variable through the environment, a decided kind through the lattice
/// (outside it, the kind itself), and an undecided expression stays
/// undecided. A null-typed operand stands for every member too:
/// arithmetic over it answers null, which a boolean position admits.
fn operand_type(operand: &Expr, env: TypeEnv<'_>) -> OperandType {
    match &unparen(operand).kind {
        ExprKind::Literal(LiteralValue::Null) => OperandType::Any,
        // A property read stays unconstrained unless the base's carried
        // type decides it (a LOAD CSV row's field is a String).
        ExprKind::Property(_) if derived_type_in(operand, env).is_none() => OperandType::Any,
        ExprKind::Parameter(name) if relate_core::auto_literal(name).is_none() => OperandType::Any,
        _ => match derived_type_in(unparen(operand), env) {
            Some(DerivedType::Kind(StaticArgKind::Null)) => OperandType::Any,
            Some(DerivedType::Kind(kind)) => {
                TypeUnion::of_kind(&kind).map_or(OperandType::Outside(kind), OperandType::Members)
            }
            Some(DerivedType::Union(members)) => OperandType::Members(members),
            // A whole row as an operand keeps the undecided answer it had
            // before rows were typed; only its fields are decided.
            Some(DerivedType::CsvRow) | None => OperandType::Undecided,
        },
    }
}

/// The result type of an arithmetic operator over two operands — one
/// dispatch over [`ArithmeticOp`]. `+` also concatenates and appends, so
/// only two decided scalars give it a decided result (relate-core's one
/// operator table answers it). Every other operator quantifies over the
/// operands' domains: the union of each member pair's result, the
/// numeric pairs answered by the same core table and the rest by
/// [`pair_result`]. `None` when no pair has a result — the operand
/// error's own sentence is the caller's (from a boolean position,
/// [`arithmetic_operand_mismatch`]).
fn arithmetic_type(
    op: ArithmeticOp,
    left: &Expr,
    right: &Expr,
    env: TypeEnv<'_>,
) -> Option<DerivedType> {
    if op == ArithmeticOp::Add {
        let left = derived_type_in(left, env)?.literal_kind()?;
        let right = derived_type_in(right, env)?.literal_kind()?;
        return relate_core::binary_operator_kind(op.text(), Some(left), Some(right))
            .map(|kind| DerivedType::Kind(kind.into()));
    }
    let left = operand_type(left, env).domain()?;
    let right = operand_type(right, env).domain()?;
    left.members()
        .flat_map(|l| right.members().map(move |r| (l, r)))
        .filter_map(|(l, r)| pair_result(op, l, r))
        .reduce(TypeUnion::union)
        .map(DerivedType::Union)
}

/// One member pair's arithmetic result, total over the lattice (the
/// probed 2026.10.2 table): the numeric pairs through relate-core's
/// operator table; a duration scaled by a number on either side (`*`),
/// divided by a number (`/`), or minus a duration (`-`); an instant
/// minus a duration (`-`) is the same instant. Nothing else pairs — an
/// instant minus an instant, a duration minus an instant, a number
/// against a duration outside `*` and `/`, a string or a boolean against
/// anything.
fn pair_result(op: ArithmeticOp, left: TypeMember, right: TypeMember) -> Option<TypeUnion> {
    use TypeMember::{Date, DateTime, Duration, Float, Integer, LocalDateTime, LocalTime, Time};
    match (left, right) {
        (Float | Integer, Float | Integer) => relate_core::binary_operator_kind(
            op.text(),
            left.kind().literal_kind(),
            right.kind().literal_kind(),
        )
        .and_then(TypeUnion::of_literal),
        // A duration scaled by a number (`*`, either side), or divided
        // by a number (`/`, the duration on the left only) — a number
        // divided by a duration is no pair (probed 2026.10.2:
        // `2 / duration('P1D')` names the duration).
        (Duration, Float | Integer)
            if matches!(op, ArithmeticOp::Multiply | ArithmeticOp::Divide) =>
        {
            Some(Duration.domain())
        }
        (Float | Integer, Duration) if op == ArithmeticOp::Multiply => Some(Duration.domain()),
        // A duration minus a duration.
        (Duration, Duration) if op == ArithmeticOp::Subtract => Some(Duration.domain()),
        // An instant minus a duration is the same instant.
        (instant @ (Date | Time | LocalTime | LocalDateTime | DateTime), Duration)
            if op == ArithmeticOp::Subtract =>
        {
            Some(instant.domain())
        }
        _ => None,
    }
}

/// The operand-level arithmetic mismatch inside `expr`, if any: a
/// decided operand that admits no valid pair under the operator, with
/// the reference's own sentence (`Type mismatch: expected <signature>
/// but was <kind>`) and its own asymmetry — the left operand is judged
/// against the operator's full operand signature (an undecided right
/// operand included), the right against the left's resolved domain. The
/// walk recurses into an outer operator's operands, so a mismatch inside
/// a `+` or beside a declining shape still surfaces; `+` itself and the
/// unary signs carry no operand rule here (the module header records
/// why). A boolean position reads the whole operand's walk; every other
/// expression node answers its own operator through
/// [`arithmetic_node_mismatch`].
pub(super) fn arithmetic_operand_mismatch(expr: &Expr, env: TypeEnv<'_>) -> Option<EngineError> {
    let ExprKind::Binary(binary) = &unparen(expr).kind else {
        return None;
    };
    arithmetic_node_mismatch(expr, env)
        .or_else(|| arithmetic_operand_mismatch(&binary.left, env))
        .or_else(|| arithmetic_operand_mismatch(&binary.right, env))
}

/// One arithmetic node's own operand mismatch, without descending: the
/// left operand against the operator's full signature, then the right
/// against the left's resolved domain. The reference types arithmetic
/// wherever it is written (probed 2026.10.1: `WITH 'a' AS s RETURN s *
/// 2` is the compile-time `Type mismatch: expected Float, Integer or
/// Duration but was String`, ahead of any run-time failure such as an
/// overflowing literal pair), so the scope-ordered pass reads this at
/// every node.
pub(super) fn arithmetic_node_mismatch(expr: &Expr, env: TypeEnv<'_>) -> Option<EngineError> {
    let ExprKind::Binary(binary) = &unparen(expr).kind else {
        return None;
    };
    let op = ArithmeticOp::of(binary.op).filter(|op| *op != ArithmeticOp::Add)?;
    let left = operand_type(&binary.left, env);
    let right = operand_type(&binary.right, env);
    // The left first, against the operator's full signature.
    mismatch_of(&left, op, operand_signature(op, OperandSide::Left, ANY)).or_else(|| {
        // Then the right, against the left's resolved domain.
        let left_domain = left.domain().unwrap_or(ANY);
        mismatch_of(
            &right,
            op,
            operand_signature(op, OperandSide::Right, left_domain),
        )
    })
}

/// The operand side a signature is computed for: the left is judged
/// against the operator's full signature, the right against the left's
/// resolved domain — the reference's own asymmetry, named at the call
/// sites instead of a boolean.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OperandSide {
    Left,
    Right,
}

/// One side's operand signature: the members that admit at least one
/// valid pair under `op` — the left's against `other` (the caller
/// passes [`ANY`]: the operator's full signature), the right's against
/// the left's resolved domain. Never empty (every operator pairs some
/// members); `^`'s signature is its two numeric members, rendered as
/// the reference's own `Float` spelling ([`expected_spelling`]).
fn operand_signature(op: ArithmeticOp, side: OperandSide, other: TypeUnion) -> TypeUnion {
    let mut signature = Vec::new();
    for member in TypeMember::ALL {
        let pairs = other.members().any(|candidate| {
            let (l, r) = match side {
                OperandSide::Left => (member, candidate),
                OperandSide::Right => (candidate, member),
            };
            pair_result(op, l, r).is_some()
        });
        if pairs {
            signature.push(member);
        }
    }
    TypeUnion::from_members(&signature)
}

/// One resolved operand against a signature: a decided kind or union
/// with no member inside the signature is the mismatch, carrying the
/// reference's sentence; an unknown operand never violates one.
fn mismatch_of(
    operand: &OperandType,
    op: ArithmeticOp,
    expected: TypeUnion,
) -> Option<EngineError> {
    let was = match operand {
        OperandType::Any | OperandType::Undecided => return None,
        OperandType::Members(members) if members.within(expected).is_some() => return None,
        OperandType::Members(members) => members.camel_name(),
        OperandType::Outside(kind) => kind.camel_name(),
    };
    Some(EngineError::semantic(
        ErrorKind::InvalidArgumentType,
        format!(
            "Type mismatch: expected {} but was {was}",
            expected_spelling(op, expected)
        ),
    ))
}

/// The signature's sentence spelling: every operator renders its member
/// union, `^` the reference's own bare `Float` (an Integer operand
/// pairs — `2 ^ 2` is a Float — but the reference's sentence names
/// `Float` alone, probed 2026.10.2).
fn expected_spelling(op: ArithmeticOp, signature: TypeUnion) -> String {
    if op == ArithmeticOp::Power {
        "Float".to_string()
    } else {
        signature.camel_name()
    }
}

#[cfg(test)]
mod tests;
