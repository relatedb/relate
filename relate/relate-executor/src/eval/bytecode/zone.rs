//! Zone-level abstract evaluation of a compiled node predicate (ADR-0734
//! point 4).
//!
//! [`PreparedBytecode::eval_batch`](super::PreparedBytecode::eval_batch) asks
//! the column source for the zones of a batch's row groups — each program
//! key's `(min, max, null present)` from the file's own statistics — and runs
//! this evaluator over the SAME flat program before a cell is decoded. Every
//! value operand lifts to the set of values it may take across the group (a
//! property's non-null values lie within its `[min, max]`; a constant is
//! exact; null rides every property zone) and every program step lifts to the
//! set of three-valued results it may produce — Kleene logic for
//! `AND`/`OR`/`NOT`, interval reasoning for the comparisons and `IN`. A result
//! that cannot be `true` for any row is a proof the group holds no matching
//! row, so the filter skips it.
//!
//! The lift is an over-approximation: any operator outside
//! comparisons/`IN`/`AND`/`OR`/`NOT` and any key without a zone carry no fact
//! and never skip. A skip is therefore a proof, never a guess — a wrong zone
//! map would be a correctness bug, not a missed optimization. The
//! comparisons answer through [`compare_bounds`], the one bound table the
//! batch filter's skip and the aggregate's zone fold also read.

use std::cmp::Ordering;

use relate_core::Value;
use relate_ir::{BinaryOp, UnaryOp};

use crate::eval::expr::{in_rhs, InOperand};
use crate::exec::chunk::ColumnZone;

use super::{NodeBytecode, Op};

/// Which of true / false / null a boolean step may take for some row of the
/// group — a three-valued set as a bit field.
const TRUE: u8 = 1;
const FALSE: u8 = 2;
const NULL: u8 = 4;

/// One boolean step's possible three-valued results.
#[derive(Clone, Copy)]
struct Truth(u8);

impl Truth {
    /// Every result possible — the no-fact answer, which never skips.
    const ANY: Truth = Truth(TRUE | FALSE | NULL);

    /// Whether `true` is among the possible results, i.e. whether some row
    /// could satisfy the step.
    fn may_be_true(self) -> bool {
        self.0 & TRUE != 0
    }

    /// Apply the single-value Kleene step `f` across every operand pair.
    fn zip(lhs: Truth, rhs: Truth, f: fn(u8, u8) -> u8) -> Truth {
        let mut out = 0u8;
        for a in [TRUE, FALSE, NULL] {
            if lhs.0 & a == 0 {
                continue;
            }
            for b in [TRUE, FALSE, NULL] {
                if rhs.0 & b == 0 {
                    continue;
                }
                out |= f(a, b);
            }
        }
        Truth(out)
    }

    /// Apply the single-value step `f` across this set.
    fn map(self, f: fn(u8) -> u8) -> Truth {
        let mut out = 0u8;
        for a in [TRUE, FALSE, NULL] {
            if self.0 & a != 0 {
                out |= f(a);
            }
        }
        Truth(out)
    }
}

fn and3(a: u8, b: u8) -> u8 {
    if a == FALSE || b == FALSE {
        FALSE
    } else if a == TRUE && b == TRUE {
        TRUE
    } else {
        NULL
    }
}

fn or3(a: u8, b: u8) -> u8 {
    if a == TRUE || b == TRUE {
        TRUE
    } else if a == FALSE && b == FALSE {
        FALSE
    } else {
        NULL
    }
}

fn not3(a: u8) -> u8 {
    match a {
        TRUE => FALSE,
        FALSE => TRUE,
        _ => NULL,
    }
}

/// One value operand's possible values across the group.
#[derive(Clone)]
enum Val {
    /// No facts: any value, null included (a key whose statistics gave no
    /// orderable bounds).
    Any,
    /// The property's non-null values lie within `[lo, hi]` of one kind; null
    /// may be present. `exact` is whether the bounds are the values
    /// themselves (a folded zone) or the writer's stored statistics.
    Bounds {
        lo: Value,
        hi: Value,
        null: bool,
        exact: bool,
    },
    /// Exactly the evaluated constant (which may be null).
    Exact(Value),
}

/// One stack slot of the abstract evaluation: a value operand, or a boolean
/// step's possible results.
enum Abs {
    Value(Val),
    Truth(Truth),
}

/// Whether the program, evaluated abstractly over each key's row-group zone
/// (`zones[i]` is `code.keys[i]`'s), provably cannot hold for any row of the
/// group. `false` for anything it cannot prove — a key without a zone, an
/// operator outside comparisons/`IN`/`AND`/`OR`/`NOT`, or a malformed program
/// — so a skip is always a proof, never a guess.
pub(crate) fn proves_no_match(
    code: &NodeBytecode,
    consts: &[Option<Value>],
    zones: &[Option<ColumnZone>],
) -> bool {
    // Every program key must carry a zone: a key without one (a residual
    // column, a part that does not hold it) leaves a row it could match, so
    // the group is never skipped.
    if zones.len() != code.keys.len() || zones.iter().any(Option::is_none) {
        return false;
    }
    let mut stack: Vec<Abs> = Vec::with_capacity(8);
    for op in &code.ops {
        match *op {
            Op::LoadProp(index) => stack.push(Abs::Value(load_prop(zones, index))),
            Op::LoadConst(index) => {
                // A bound this stage has not resolved yet (lazy evaluation,
                // REL8-2756) carries no fact here: the zone pass never
                // evaluates a bound the row program might legitimately skip,
                // so the group simply is not skipped.
                let Some(Some(value)) = consts.get(index as usize) else {
                    return false;
                };
                stack.push(Abs::Value(Val::Exact(value.clone())));
            }
            Op::Binary(op) => {
                let (Some(rhs), Some(lhs)) = (stack.pop(), stack.pop()) else {
                    return false;
                };
                stack.push(binary(op, lhs, rhs));
            }
            Op::Unary(op) => {
                let Some(value) = stack.pop() else {
                    return false;
                };
                stack.push(unary(op, value));
            }
            // The abstract pass ignores the short-circuit jump and keeps
            // evaluating inline: the skipped path's result is the decisive
            // constant, which the inline `AND`/`OR` step over the left
            // operand's own truth set already contains — so the inline
            // result is an over-approximation of both paths, never a
            // missed possibility.
            Op::JumpIfDecided { .. } => {}
        }
    }
    matches!(stack.pop(), Some(Abs::Truth(truth)) if !truth.may_be_true())
}

/// A property's zone as its possible non-null bounds (the stats already voided
/// a NaN or all-null bound to none, which answers `Any`).
fn load_prop(zones: &[Option<ColumnZone>], index: u16) -> Val {
    match zones.get(index as usize).and_then(Option::as_ref) {
        Some(zone) => match zone.min_max() {
            Some((lo, hi)) => Val::Bounds {
                lo: lo.clone(),
                hi: hi.clone(),
                null: zone.null_present(),
                exact: zone.bounds_exact(),
            },
            None => Val::Any,
        },
        None => Val::Any,
    }
}

/// The possible results of one program step over two abstract operands.
fn binary(op: BinaryOp, lhs: Abs, rhs: Abs) -> Abs {
    match op {
        BinaryOp::And | BinaryOp::Or => {
            let (Abs::Truth(lhs), Abs::Truth(rhs)) = (lhs, rhs) else {
                return Abs::Truth(Truth::ANY);
            };
            match op {
                BinaryOp::And => Abs::Truth(Truth::zip(lhs, rhs, and3)),
                _ => Abs::Truth(Truth::zip(lhs, rhs, or3)),
            }
        }
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Gt
        | BinaryOp::Lte
        | BinaryOp::Gte => {
            let (Abs::Value(lhs), Abs::Value(rhs)) = (lhs, rhs) else {
                return Abs::Truth(Truth::ANY);
            };
            Abs::Truth(compare(&lhs, &rhs, op))
        }
        BinaryOp::In => {
            let (Abs::Value(lhs), Abs::Value(rhs)) = (lhs, rhs) else {
                return Abs::Truth(Truth::ANY);
            };
            Abs::Truth(membership(&lhs, &rhs))
        }
        // Arithmetic, `XOR`, the string predicates, `=~`: no fact.
        _ => Abs::Truth(Truth::ANY),
    }
}

/// The possible results of one unary step over its abstract operand.
fn unary(op: UnaryOp, value: Abs) -> Abs {
    match op {
        UnaryOp::Not => match value {
            Abs::Truth(truth) => Abs::Truth(truth.map(not3)),
            _ => Abs::Truth(Truth::ANY),
        },
        UnaryOp::IsNull | UnaryOp::IsNotNull => match value {
            Abs::Value(val) => Abs::Truth(is_null_truth(&val, op == UnaryOp::IsNull)),
            _ => Abs::Truth(Truth::ANY),
        },
        // Unary `+`/`-`: a value operator, outside the predicate vocabulary.
        _ => Abs::Truth(Truth::ANY),
    }
}

/// The possible results of `x IS [NOT] NULL` over a value operand.
fn is_null_truth(value: &Val, want_null: bool) -> Truth {
    let (null_possible, non_null_possible) = match span(value) {
        Some(span) => (span.null, span.bounds.is_some()),
        None => (true, true),
    };
    let mut bits = 0u8;
    if (want_null && null_possible) || (!want_null && non_null_possible) {
        bits |= TRUE;
    }
    if (want_null && non_null_possible) || (!want_null && null_possible) {
        bits |= FALSE;
    }
    Truth(bits)
}

/// A value operand's non-null bounds (`None` = no non-null value possible) and
/// null possibility; `exact` says whether the bounds are its values.
struct Span {
    bounds: Option<(Value, Value)>,
    null: bool,
    exact: bool,
}

/// `None` for the no-fact operand (`Val::Any`).
fn span(value: &Val) -> Option<Span> {
    match value {
        Val::Any => None,
        Val::Exact(value) if value.is_null() => Some(Span {
            bounds: None,
            null: true,
            exact: true,
        }),
        Val::Exact(value) => Some(Span {
            bounds: Some((value.clone(), value.clone())),
            null: false,
            exact: true,
        }),
        Val::Bounds {
            lo,
            hi,
            null,
            exact,
        } => Some(Span {
            bounds: Some((lo.clone(), hi.clone())),
            null: *null,
            exact: *exact,
        }),
    }
}

/// The possible results of `lhs op rhs` over two value operands.
fn compare(lhs: &Val, rhs: &Val, op: BinaryOp) -> Truth {
    let (Some(lhs), Some(rhs)) = (span(lhs), span(rhs)) else {
        return Truth::ANY;
    };
    let mut bits = 0u8;
    // A null operand makes any comparison null, whatever the other side is;
    // a typed column's single kind makes the non-null pairs uniform.
    if lhs.null || rhs.null {
        bits |= NULL;
    }
    if let (Some((llo, lhi)), Some((rlo, rhi))) = (&lhs.bounds, &rhs.bounds) {
        let lhs_bounds = Bounds {
            lo: llo,
            hi: lhi,
            exact: lhs.exact,
        };
        let rhs_bounds = Bounds {
            lo: rlo,
            hi: rhi,
            exact: rhs.exact,
        };
        let (may_true, may_false, may_null) = compare_bounds(lhs_bounds, rhs_bounds, op);
        if may_true {
            bits |= TRUE;
        }
        if may_false {
            bits |= FALSE;
        }
        if may_null {
            bits |= NULL;
        }
    }
    Truth(bits)
}

/// One operand of [`compare_bounds`]: its non-null bounds and whether those
/// bounds are the values themselves. A zone folded from a decoded buffer and
/// a query constant are exact; a zone seeded from the file's statistics is
/// not, because a string bound is the writer's truncation at 64 bytes.
#[derive(Clone, Copy)]
pub(crate) struct Bounds<'a> {
    pub(crate) lo: &'a Value,
    pub(crate) hi: &'a Value,
    pub(crate) exact: bool,
}

impl<'a> Bounds<'a> {
    /// A single value (a query constant) is its own exact bound.
    pub(crate) fn single(value: &'a Value) -> Bounds<'a> {
        Bounds {
            lo: value,
            hi: value,
            exact: true,
        }
    }
}

/// Whether some `a` in `lhs`'s bounds and `b` in `rhs`'s orders as `op` —
/// the one zone-bound comparison the batch filter's skip, the bytecode zone
/// check and the aggregate's zone fold read. Each bound set is one kind, so
/// the extremes decide: `<` holds for some pair iff it holds at the left's
/// low and the right's high, `>` iff at the left's high and the right's low,
/// and an incomparable pair (a cross-kind zone against the constant) is null
/// for every pair. The three flags are `(may be true, may be false, may be
/// null)`.
///
/// A null bound makes every comparison null — no pair is true or false — so a
/// consumer that reaches one (the aggregate fold evaluates a parameter bound
/// before any zone is consulted) never skips or folds on it. A NaN constant
/// is decided by the same table, never a special case: equality is false
/// ([`Value::cypher_eq`]'s NaN arm), its negation true, and an ordering null
/// ([`Value::compare`]'s NaN arm) — every consumer answers the one value.
///
/// An inexact bound set is never read as a value: equal bounds mean one value
/// only when both sides are exact. An inexact pair that collapses to one bound
/// proves nothing at all — not that its one bound is the value (a string bound
/// is the writer's 64-byte truncation, so longer values may share the prefix; a
/// Float statistic places a NaN-bearing group's bounds on the finite values
/// alone), and not even an interval for the ordering comparisons (a writer that
/// truncates the maximum instead of rounding it up leaves it a lower bound).
pub(crate) fn compare_bounds(lhs: Bounds<'_>, rhs: Bounds<'_>, op: BinaryOp) -> (bool, bool, bool) {
    let (llo, lhi, rlo, rhi) = (lhs.lo, lhs.hi, rhs.lo, rhs.hi);
    if [llo, lhi, rlo, rhi].iter().any(|bound| bound.is_null()) {
        return (false, false, true);
    }
    let collapsed = |bounds: &Bounds<'_>| {
        !bounds.exact && bounds.lo.compare(bounds.hi) == Some(Ordering::Equal)
    };
    // The exactness rule: equal bounds are one value only when they are the
    // values, so an inexact pair that collapses to one bound proves nothing
    // for any comparison. Not a value — longer truncations may share the
    // prefix — and not even an interval: a writer that truncates a string
    // maximum instead of rounding it up leaves it a lower bound, so a value
    // can sit on either side of the pair.
    if collapsed(&lhs) || collapsed(&rhs) {
        return (true, true, true);
    }
    let lt = |a: &Value, b: &Value| a.compare(b) == Some(Ordering::Less);
    let le = |a: &Value, b: &Value| matches!(a.compare(b), Some(Ordering::Less | Ordering::Equal));
    let gt = |a: &Value, b: &Value| a.compare(b) == Some(Ordering::Greater);
    let ge =
        |a: &Value, b: &Value| matches!(a.compare(b), Some(Ordering::Greater | Ordering::Equal));
    // One kind each side: every value pair orders, or none does.
    let comparable = llo.compare(rhi).is_some() || lhi.compare(rlo).is_some();
    match op {
        BinaryOp::Eq => {
            // Equal bounds are one value: an inexact pair that could not be
            // read that way returned above.
            let single_equal = llo.compare(lhi) == Some(Ordering::Equal)
                && rlo.compare(rhi) == Some(Ordering::Equal)
                && llo.cypher_eq(rlo) == Value::Bool(true);
            (may_equal(llo, lhi, rlo, rhi), !single_equal, false)
        }
        // `<>` is the negation of `=` for non-null operands (and never null):
        // its truth set swaps the equality's.
        BinaryOp::Neq => {
            let (may_true, may_false, _) = compare_bounds(lhs, rhs, BinaryOp::Eq);
            (may_false, may_true, false)
        }
        BinaryOp::Lt if !comparable => (false, false, true),
        BinaryOp::Lt => (lt(llo, rhi), ge(lhi, rlo), false),
        BinaryOp::Lte if !comparable => (may_equal(llo, lhi, rlo, rhi), false, true),
        BinaryOp::Lte => (le(llo, rhi), gt(lhi, rlo), false),
        BinaryOp::Gt if !comparable => (false, false, true),
        BinaryOp::Gt => (gt(lhi, rlo), le(llo, rhi), false),
        BinaryOp::Gte if !comparable => (may_equal(llo, lhi, rlo, rhi), false, true),
        BinaryOp::Gte => (ge(lhi, rlo), lt(llo, rhi), false),
        _ => (false, false, false),
    }
}

/// Whether some value in `[llo, lhi]` equals some value in `[rlo, rhi]` —
/// equality is orderability's `Equal`, so the ranges overlap iff one side's
/// low end does not exceed the other's high end. A cross-kind or NaN pair
/// (incomparable) can equal nothing.
fn may_equal(llo: &Value, lhi: &Value, rlo: &Value, rhi: &Value) -> bool {
    let le = |a: &Value, b: &Value| matches!(a.compare(b), Some(Ordering::Less | Ordering::Equal));
    le(llo, rhi) && le(rlo, lhi)
}

/// The possible results of `lhs IN rhs` over two value operands, following
/// [`in_rhs`]'s operand policy: a null right operand is null, a scalar is the
/// one-element list ([`Value::cypher_eq`]'s equality), a list is membership,
/// and a container errors on the row path — no fact, so never a skip.
fn membership(lhs: &Val, rhs: &Val) -> Truth {
    let Val::Exact(rhs) = rhs else {
        return Truth::ANY;
    };
    match in_rhs(rhs) {
        InOperand::Null => Truth(NULL),
        InOperand::Scalar => compare(lhs, &Val::Exact(rhs.clone()), BinaryOp::Eq),
        InOperand::List(members) => membership_list(lhs, members),
        InOperand::Container => Truth::ANY,
    }
}

/// The possible results of `lhs IN <members>`: `true` iff some non-null
/// member equals some possible non-null value; `false` iff the left side may
/// be non-null and no null member could turn a mismatch into null; null iff
/// the left side may be null (or a null member could decide it). A skip only
/// ever needs `true` absent, so the null/false halves answer conservatively.
/// A single-value bound set is trusted only when it is exact: an inexact
/// pair's equal bounds may hide a longer value or a NaN.
fn membership_list(lhs: &Val, members: &[Value]) -> Truth {
    let Some(span) = span(lhs) else {
        return Truth::ANY;
    };
    let has_null_member = members.iter().any(Value::is_null);
    let mut bits = 0u8;
    let equal_possible = span.bounds.as_ref().is_some_and(|(lo, hi)| {
        members
            .iter()
            .filter(|member| !member.is_null())
            .any(|member| may_equal(lo, hi, member, member))
    });
    if equal_possible {
        bits |= TRUE;
    }
    if !has_null_member {
        if let Some((lo, hi)) = &span.bounds {
            let single = span.exact && lo.compare(hi) == Some(Ordering::Equal);
            let pinned = single && members.iter().any(|m| lo.cypher_eq(m) == Value::Bool(true));
            if !pinned {
                bits |= FALSE;
            }
        }
    }
    if span.null {
        bits |= NULL;
    }
    Truth(bits)
}

#[cfg(test)]
mod tests;
