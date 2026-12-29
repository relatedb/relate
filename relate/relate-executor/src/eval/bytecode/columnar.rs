//! The columnar predicate evaluators (ADR-0726): the compiled node predicate
//! interpreted over typed buffers, in the three domains a property store needs
//! — one row's exact cells ([`NodeBytecode::holds_cells`]), a whole row
//! group's statistics ([`NodeBytecode::zone_verdict`]), and a whole row
//! group's encoded columns ([`NodeBytecode::group_mask`]) — so a store prunes
//! a group from its zone map before decoding anything, and evaluates what
//! survives through Vortex compare kernels over the encoded array.
//!
//! All three read the same flat program [`super::PreparedBytecode`] runs,
//! through the same `AND`/`OR` short-circuit and the same `binary_pure`/`unary`
//! operators; they hold no graph, so the operations that need one —
//! row-invariant bounds beyond a pre-evaluated value, `toLower`/`toUpper`,
//! `=~`, arithmetic — decline (`None`) instead of answering. A decline leaves
//! the caller's row evaluator to answer, never a guess.
//!
//! The zone domain is an over-approximation: a [`Truths`] set only ever
//! widens what a group's rows may produce, so the one answer that prunes — a
//! set without `True` — can never drop a matching row.

use std::cmp::Ordering;

use relate_core::{Result, Value};
use relate_ir::{BinaryOp, UnaryOp};
use relate_names::{NamedToken, PropKeyId};
use vortex::array::arrays::{BoolArray, ConstantArray};
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray};
use vortex::dtype::{DType, PType};
use vortex::mask::Mask;
use vortex::scalar::Scalar;

use super::{NodeBytecode, Op};
use crate::eval::{binary_pure, left_decides, predicate_value_holds, unary};
use crate::graph::vortex_store::compat;

/// One key's row-group evidence for the zone check: whether a null and a
/// non-null slot may appear, and the non-null values' proven bounds (`None`
/// on either side is no proof — every consumer treats a bound as exact, so
/// callers keep only the statistics a writer proves).
#[derive(Clone, Debug)]
pub(crate) struct ZoneCell {
    pub(crate) null: bool,
    pub(crate) non_null: bool,
    pub(crate) min: Option<Value>,
    pub(crate) max: Option<Value>,
}

impl ZoneCell {
    /// No proven facts: a null and any non-null value may appear, so no
    /// comparison is ruled out.
    pub(crate) fn any() -> ZoneCell {
        ZoneCell {
            null: true,
            non_null: true,
            min: None,
            max: None,
        }
    }

    fn bounds(&self) -> Option<(&Value, &Value)> {
        match (&self.min, &self.max) {
            (Some(min), Some(max)) => Some((min, max)),
            _ => None,
        }
    }
}

/// A compiled predicate's answer over one row group's zone map: no row can
/// match, every row does, or the group must be evaluated — the store decodes
/// only a `Mixed` group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZoneAnswer {
    NoRow,
    EveryRow,
    Mixed,
}

/// The three Cypher truth values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Null,
}

/// Which truth values an expression may take over a row group. Every set is
/// an over-approximation, so a missing `t` is the only answer that prunes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Truths {
    t: bool,
    f: bool,
    n: bool,
}

impl Truths {
    fn exact(truth: Truth) -> Truths {
        Truths {
            t: truth == Truth::True,
            f: truth == Truth::False,
            n: truth == Truth::Null,
        }
    }

    fn any() -> Truths {
        Truths {
            t: true,
            f: true,
            n: true,
        }
    }

    fn possible(self) -> impl Iterator<Item = Truth> {
        [
            (Truth::True, self.t),
            (Truth::False, self.f),
            (Truth::Null, self.n),
        ]
        .into_iter()
        .filter_map(|(truth, possible)| possible.then_some(truth))
    }

    fn flip(self) -> Truths {
        Truths {
            t: self.f,
            f: self.t,
            n: self.n,
        }
    }

    /// The group-level answer: a set without `True` can never match; a set
    /// that is `True` alone matches EVERY row (a widened set keeps `f`/`n`
    /// open, so this needs both closed); anything else must be evaluated.
    fn verdict(self) -> ZoneAnswer {
        if !self.t {
            ZoneAnswer::NoRow
        } else if !self.f && !self.n {
            ZoneAnswer::EveryRow
        } else {
            ZoneAnswer::Mixed
        }
    }

    fn combine(self, other: Truths, op: fn(Truth, Truth) -> Truth) -> Truths {
        let mut out = Truths::default();
        for left in self.possible() {
            for right in other.possible() {
                match op(left, right) {
                    Truth::True => out.t = true,
                    Truth::False => out.f = true,
                    Truth::Null => out.n = true,
                }
            }
        }
        out
    }
}

fn and3(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::False, _) | (_, Truth::False) => Truth::False,
        (Truth::True, Truth::True) => Truth::True,
        _ => Truth::Null,
    }
}

fn or3(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::True, _) | (_, Truth::True) => Truth::True,
        (Truth::False, Truth::False) => Truth::False,
        _ => Truth::Null,
    }
}

/// One stack slot of the zone evaluator: a property's zone, a bound
/// constant, or a predicate outcome.
enum Abs {
    Prop(ZoneCell),
    Const(Value),
    Truth(Truths),
}

/// One comparison operand in the zone evaluator.
enum Operand {
    Prop(ZoneCell),
    Const(Value),
}

impl Operand {
    fn null_possible(&self) -> bool {
        match self {
            Self::Prop(cell) => cell.null,
            Self::Const(value) => value.is_null(),
        }
    }

    fn non_null_possible(&self) -> bool {
        match self {
            Self::Prop(cell) => cell.non_null,
            Self::Const(value) => !value.is_null(),
        }
    }

    fn bounds(&self) -> Option<(&Value, &Value)> {
        match self {
            Self::Prop(cell) => cell.bounds(),
            Self::Const(value) => (!value.is_null()).then_some((value, value)),
        }
    }
}

/// Whether two bounded values can compare at all: numbers compare across
/// Int/Float, and equal variants compare within themselves. Every other pair
/// is unequal for every row, and an ordering over it is null — never true.
fn comparable_kinds(left: &Value, right: &Value) -> bool {
    use Value::{Bool, Float, Int, String};
    matches!(
        (left, right),
        (Int(_) | Float(_), Int(_) | Float(_)) | (String(_), String(_)) | (Bool(_), Bool(_))
    )
}

fn pop_operand(stack: &mut Vec<Abs>) -> Option<Operand> {
    match stack.pop()? {
        Abs::Prop(cell) => Some(Operand::Prop(cell)),
        Abs::Const(value) => Some(Operand::Const(value)),
        Abs::Truth(_) => None,
    }
}

fn pop_truth(stack: &mut Vec<Abs>) -> Option<Truths> {
    match stack.pop()? {
        Abs::Truth(truths) => Some(truths),
        _ => None,
    }
}

/// Pop two comparison operands, the right one first (`Binary` pushes left,
/// then right).
fn pop_pair(stack: &mut Vec<Abs>) -> Option<(Operand, Operand)> {
    let right = pop_operand(stack)?;
    let left = pop_operand(stack)?;
    Some((left, right))
}

/// `a = b` over two group cells: equality can hold when both sides may be
/// non-null and the proven ranges can meet; a null operand makes the result
/// null. The false branch is left open (a widened set never prunes).
fn eq_truths(left: &Operand, right: &Operand) -> Truths {
    let n = left.null_possible() || right.null_possible();
    if !(left.non_null_possible() && right.non_null_possible()) {
        return Truths {
            t: false,
            f: false,
            n,
        };
    }
    let (Some((low_l, high_l)), Some((low_r, high_r))) = (left.bounds(), right.bounds()) else {
        return Truths::any();
    };
    if !comparable_kinds(low_l, low_r) {
        return Truths {
            t: false,
            f: true,
            n,
        };
    }
    // Exact single values on both sides settle equality for every row: a
    // `min == max` bound is one value, so `=` is that pair's own answer.
    let single_l = low_l.compare(high_l) == Some(Ordering::Equal);
    let single_r = low_r.compare(high_r) == Some(Ordering::Equal);
    if single_l && single_r {
        let equal = low_l.compare(low_r) == Some(Ordering::Equal);
        return Truths {
            t: equal,
            f: !equal,
            n,
        };
    }
    // The ranges meet when each side's high bound reaches the other's low
    // one; an incomparable pair (a NaN bound) proves nothing.
    let t = match (high_l.compare(low_r), high_r.compare(low_l)) {
        (Some(a), Some(b)) => a != Ordering::Less && b != Ordering::Less,
        _ => true,
    };
    Truths { t, f: true, n }
}

/// `a < b` and its three siblings over two group cells: the ordering can hold
/// when some pair of the proven ranges satisfies it, and a cross-kind pair is
/// null for every row.
fn ordering_truths(op: BinaryOp, left: &Operand, right: &Operand) -> Truths {
    let n = left.null_possible() || right.null_possible();
    if !(left.non_null_possible() && right.non_null_possible()) {
        return Truths {
            t: false,
            f: false,
            n,
        };
    }
    let (Some((low_l, high_l)), Some((low_r, high_r))) = (left.bounds(), right.bounds()) else {
        return Truths::any();
    };
    if !comparable_kinds(low_l, low_r) {
        // A cross-kind ordering is null for every row, never true or false.
        return Truths {
            t: false,
            f: false,
            n: true,
        };
    }
    // An incomparable bound (a NaN) proves nothing, so it keeps `true` open.
    let t = match op {
        BinaryOp::Lt => low_l.compare(high_r).is_none_or(|o| o == Ordering::Less),
        BinaryOp::Lte => low_l.compare(high_r) != Some(Ordering::Greater),
        BinaryOp::Gt => high_l.compare(low_r).is_none_or(|o| o == Ordering::Greater),
        BinaryOp::Gte => high_l.compare(low_r) != Some(Ordering::Less),
        _ => true,
    };
    Truths { t, f: true, n }
}

/// `x IN list` over a group cell and a bound list: true when some member can
/// equal a possible value, null when a member is null and no member matched,
/// false otherwise.
fn in_truths(value: &Operand, list: &Operand) -> Option<Truths> {
    let Operand::Const(list) = list else {
        return None;
    };
    match list {
        Value::Null => Some(Truths::exact(Truth::Null)),
        Value::List(items) => {
            let mut t = false;
            for item in items.iter() {
                if eq_truths(value, &Operand::Const(item.clone())).t {
                    t = true;
                    break;
                }
            }
            Some(Truths {
                t,
                f: value.non_null_possible(),
                n: value.null_possible() || items.iter().any(Value::is_null),
            })
        }
        _ => None,
    }
}

fn is_null_truths(value: &Operand, is_null: bool) -> Truths {
    let null = value.null_possible();
    let non_null = value.non_null_possible();
    if is_null {
        Truths {
            t: null,
            f: non_null,
            n: false,
        }
    } else {
        Truths {
            t: non_null,
            f: null,
            n: false,
        }
    }
}

/// The comparison operators the columnar domains answer: the six comparisons
/// and `IN`.
fn columnar_compare(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Gt
            | BinaryOp::Lte
            | BinaryOp::Gte
            | BinaryOp::In
    )
}

fn columnar_binary(op: BinaryOp) -> bool {
    columnar_compare(op) || matches!(op, BinaryOp::And | BinaryOp::Or)
}

fn columnar_unary(op: UnaryOp) -> bool {
    matches!(op, UnaryOp::Not | UnaryOp::IsNull | UnaryOp::IsNotNull)
}

impl NodeBytecode {
    /// The compiled program's property keys, in key-slot order — the store's
    /// columnar filter resolves each to the typed column it carries.
    pub(crate) fn key_slots(&self) -> &[NamedToken<PropKeyId>] {
        &self.keys
    }

    /// The program's answer over one row group whose key cells `cell`
    /// describes: no row can match, every row does, or the group must be
    /// evaluated. `Ok(None)` = the program holds an operation outside the
    /// columnar vocabulary, or a bound `consts` does not carry — a decline,
    /// never an answer.
    pub(crate) fn zone_verdict(
        &self,
        consts: &[Value],
        mut cell: impl FnMut(u16) -> Result<ZoneCell>,
    ) -> Result<Option<ZoneAnswer>> {
        let mut stack: Vec<Abs> = Vec::with_capacity(8);
        let mut pc = 0;
        while let Some(&op) = self.ops.get(pc) {
            pc += 1;
            match op {
                Op::LoadProp(idx) => stack.push(Abs::Prop(cell(idx)?)),
                Op::LoadConst(idx) => match consts.get(usize::from(idx)) {
                    Some(value) => stack.push(Abs::Const(value.clone())),
                    None => return Ok(None),
                },
                Op::Binary(op) if columnar_compare(op) => {
                    let Some((left, right)) = pop_pair(&mut stack) else {
                        return Ok(None);
                    };
                    let truths = match op {
                        BinaryOp::In => match in_truths(&left, &right) {
                            Some(truths) => truths,
                            None => return Ok(None),
                        },
                        BinaryOp::Eq => eq_truths(&left, &right),
                        BinaryOp::Neq => eq_truths(&left, &right).flip(),
                        _ => ordering_truths(op, &left, &right),
                    };
                    stack.push(Abs::Truth(truths));
                }
                Op::Binary(op @ (BinaryOp::And | BinaryOp::Or)) => {
                    let Some(right) = pop_truth(&mut stack) else {
                        return Ok(None);
                    };
                    let Some(left) = pop_truth(&mut stack) else {
                        return Ok(None);
                    };
                    let combine = if op == BinaryOp::And { and3 } else { or3 };
                    stack.push(Abs::Truth(left.combine(right, combine)));
                }
                Op::Unary(op @ (UnaryOp::IsNull | UnaryOp::IsNotNull)) => {
                    let Some(value) = pop_operand(&mut stack) else {
                        return Ok(None);
                    };
                    stack.push(Abs::Truth(is_null_truths(&value, op == UnaryOp::IsNull)));
                }
                Op::Unary(UnaryOp::Not) => {
                    let Some(truths) = pop_truth(&mut stack) else {
                        return Ok(None);
                    };
                    stack.push(Abs::Truth(truths.flip()));
                }
                // The short-circuit skips a right operand the left decides;
                // `AND`/`OR` over the widened sets answers the same truth
                // value for every pair the left could decide, so the jump
                // needs no arm here.
                Op::JumpIfDecided { .. } => {}
                _ => return Ok(None),
            }
        }
        Ok(match stack.pop() {
            Some(Abs::Truth(truths)) => Some(truths.verdict()),
            _ => None,
        })
    }

    /// Whether the program holds for one row whose key cells `cell` yields
    /// (a decoded group column's value; a null slot is `Value::Null`).
    /// `Ok(None)` = the program holds an operation outside the columnar
    /// vocabulary, or a bound `consts` does not carry.
    pub(crate) fn holds_cells(
        &self,
        consts: &[Value],
        stack: &mut Vec<Value>,
        mut cell: impl FnMut(u16) -> Value,
    ) -> Result<Option<bool>> {
        stack.clear();
        let mut pc = 0;
        while let Some(&op) = self.ops.get(pc) {
            pc += 1;
            match op {
                Op::LoadProp(idx) => stack.push(cell(idx)),
                Op::LoadConst(idx) => match consts.get(usize::from(idx)) {
                    Some(value) => stack.push(value.clone()),
                    None => return Ok(None),
                },
                Op::Binary(bin_op) if columnar_binary(bin_op) => {
                    let rhs = stack.pop().expect("bytecode stack underflow (rhs)");
                    let lhs = stack.pop().expect("bytecode stack underflow (lhs)");
                    stack.push(binary_pure(None, bin_op, lhs, rhs)?);
                }
                Op::Unary(un_op) if columnar_unary(un_op) => {
                    let v = stack.pop().expect("bytecode stack underflow (unary)");
                    stack.push(unary(un_op, v)?);
                }
                Op::JumpIfDecided { decisive, target } => {
                    let left = stack.last_mut().expect("bytecode stack underflow (jump)");
                    if left_decides(decisive, left)? {
                        *left = Value::Bool(decisive);
                        pc = usize::from(target);
                    }
                }
                _ => return Ok(None),
            }
        }
        let Some(top) = stack.pop() else {
            return Ok(None);
        };
        Ok(Some(predicate_value_holds(&top)?))
    }
}

/// One row group's vectorized answer: the rows the program holds on (`keep`),
/// the key slots its zone map settled without reading the column, and how
/// many compare kernels ran over an encoded group array.
pub(crate) struct GroupMask {
    pub(crate) keep: Mask,
    pub(crate) settled: Vec<u16>,
    pub(crate) kernels: usize,
}

/// One row group's Cypher truth pair: the rows where the expression is true
/// and the rows where it is false; every other row is null.
struct GroupTruth {
    t: Mask,
    f: Mask,
}

impl GroupTruth {
    fn constant(truth: Truth, rows: usize) -> GroupTruth {
        let all = Mask::new_true(rows);
        let none = Mask::new_false(rows);
        match truth {
            Truth::True => GroupTruth { t: all, f: none },
            Truth::False => GroupTruth { t: none, f: all },
            Truth::Null => GroupTruth {
                t: none.clone(),
                f: none,
            },
        }
    }
}

/// One stack slot of the vectorized evaluator: a property's encoded group
/// column (its array fetched lazily, only when no zone answer settles it), a
/// bound constant, or a boolean mask.
enum Vector {
    Prop { slot: u16, zone: ZoneCell },
    Const(Value),
    Truth(GroupTruth),
}

/// One comparison operand of the vectorized evaluator.
enum Side {
    Array(ArrayRef),
    Const(Value),
}

impl Side {
    fn is_float_column(&self) -> bool {
        matches!(
            self,
            Side::Array(array)
                if matches!(array.dtype(), DType::Primitive(ptype, _) if ptype.is_float())
        )
    }
}

/// The singleton truth a zone set proves, or `None` when the set leaves more
/// than one truth value open (the one case that still needs the column: a
/// widened set keeps `NULL` indistinguishable from `FALSE` under `NOT`).
fn settled_truth(truths: Truths) -> Option<Truth> {
    match (truths.t, truths.f, truths.n) {
        (true, false, false) => Some(Truth::True),
        (false, true, false) => Some(Truth::False),
        (false, false, true) => Some(Truth::Null),
        _ => None,
    }
}

/// The zone set of one comparison over the two operands' group cells.
fn compare_truths(op: BinaryOp, left: &Operand, right: &Operand) -> Option<Truths> {
    Some(match op {
        BinaryOp::In => in_truths(left, right)?,
        BinaryOp::Eq => eq_truths(left, right),
        BinaryOp::Neq => eq_truths(left, right).flip(),
        BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte => {
            ordering_truths(op, left, right)
        }
        _ => return None,
    })
}

/// The Vortex compare operator of a Cypher comparison.
fn compare_operator(
    op: BinaryOp,
) -> Option<vortex::array::scalar_fn::builtin::operators::CompareOperator> {
    use vortex::array::scalar_fn::builtin::operators::CompareOperator;
    Some(match op {
        BinaryOp::Eq => CompareOperator::Eq,
        BinaryOp::Neq => CompareOperator::NotEq,
        BinaryOp::Lt => CompareOperator::Lt,
        BinaryOp::Lte => CompareOperator::Lte,
        BinaryOp::Gt => CompareOperator::Gt,
        BinaryOp::Gte => CompareOperator::Gte,
        _ => return None,
    })
}

/// Whether `value` and `dtype` are the same Cypher kind — the only pairs a
/// comparison can order (a cross-kind pair is null for every row, which the
/// zone set already settled).
fn same_kind(value: &Value, dtype: &DType) -> bool {
    matches!(
        (value, dtype),
        (Value::Int(_), DType::Primitive(ptype, _)) if ptype.is_int()
    ) || matches!(
        (value, dtype),
        (Value::Float(_), DType::Primitive(ptype, _)) if ptype.is_float()
    ) || matches!((value, dtype), (Value::String(_), DType::Utf8(_)))
        || matches!((value, dtype), (Value::Bool(_), DType::Bool(_)))
}

/// Whether the integer `value` is exactly representable at `ptype`.
fn fits_int(value: i64, ptype: PType) -> bool {
    if ptype.is_unsigned_int() {
        value >= 0 && u64::try_from(value).is_ok_and(|v| v <= ptype.max_value_as_u64())
    } else {
        PType::min_signed_ptype_for_value(value).byte_width() <= ptype.byte_width()
    }
}

/// The comparison constant at one encoded column's dtype: the bound value's
/// scalar, cast to the column's physical width only when the integer fits
/// exactly. `None` on a cross-kind pair or a value the width cannot hold —
/// the kernel cannot order it, and the row evaluator answers.
fn comparison_constant(value: &Value, dtype: &DType, rows: usize) -> Option<ArrayRef> {
    if !same_kind(value, dtype) {
        return None;
    }
    let scalar = match value {
        Value::Int(value) => Scalar::from(*value),
        Value::Float(value) => Scalar::from(*value),
        Value::String(value) => Scalar::from(value.as_ref()),
        Value::Bool(value) => Scalar::from(*value),
        _ => return None,
    };
    let scalar = if scalar.dtype().eq_ignore_nullability(dtype) {
        scalar
    } else {
        // A narrowed integer column: only an exact fit may compare, so a
        // conversion the width cannot hold declines rather than wraps.
        match (value, dtype) {
            (Value::Int(value), DType::Primitive(ptype, _)) if fits_int(*value, *ptype) => {
                scalar.cast(dtype).ok()?
            }
            _ => return None,
        }
    };
    Some(ConstantArray::new(scalar, rows).into_array())
}

/// The comparison's truth pair over one group's encoded column (or two
/// columns), through the Vortex compare kernel. `None` when the kernel cannot
/// answer: a float column stays on the row evaluator — Vortex orders floats
/// totally (a NaN sorts past infinity and equals itself), while Cypher's
/// ordering is partial and its equality numeric — and so does a dtype the
/// constant does not reach.
fn run_compare(
    left: &Side,
    right: &Side,
    op: BinaryOp,
    rows: usize,
    ctx: &mut ExecutionCtx,
) -> Option<GroupTruth> {
    if left.is_float_column() || right.is_float_column() {
        return None;
    }
    let operator = compare_operator(op)?;
    let lhs = match left {
        Side::Array(array) => array.clone(),
        Side::Const(value) => match right {
            Side::Array(array) => comparison_constant(value, array.dtype(), rows)?,
            Side::Const(_) => return None,
        },
    };
    let rhs = match right {
        Side::Array(array) => array.clone(),
        Side::Const(value) => match left {
            Side::Array(array) => comparison_constant(value, array.dtype(), rows)?,
            Side::Const(_) => return None,
        },
    };
    let result = compat::compare(lhs, rhs, operator).ok()?;
    let bools = result.execute::<BoolArray>(ctx).ok()?;
    if bools.len() != rows {
        return None;
    }
    let valid = bools.validity().ok()?.execute_mask(rows, ctx).ok()?;
    let bits = Mask::from_buffer(bools.into_bit_buffer());
    let t = &bits & &valid;
    let f = !&bits & &valid;
    Some(GroupTruth { t, f })
}

/// One carried column's group-level `=` answer against a scalar — the same
/// zone facts a compiled comparison reads, so a group the bounds rule out
/// is pruned without a column read.
pub(crate) fn equality_verdict(zone: &ZoneCell, value: &Value) -> ZoneAnswer {
    eq_truths(&Operand::Prop(zone.clone()), &Operand::Const(value.clone())).verdict()
}

/// One carried column's `=` answer over a group's encoded array through the
/// same compare kernel a compiled comparison runs. `None` when the kernel
/// cannot answer the pair (a float column, a cross-kind value, a dtype the
/// constant does not reach) — a decline, never an empty answer.
pub(crate) fn equality_mask(
    array: &ArrayRef,
    value: &Value,
    ctx: &mut ExecutionCtx,
) -> Option<Mask> {
    run_compare(
        &Side::Array(array.clone()),
        &Side::Const(value.clone()),
        BinaryOp::Eq,
        array.len(),
        ctx,
    )
    .map(|truth| truth.t)
}

/// The null test's truth pair over one group's encoded column.
fn null_test(
    array: &ArrayRef,
    is_null: bool,
    rows: usize,
    ctx: &mut ExecutionCtx,
) -> Option<GroupTruth> {
    let valid = array.validity().ok()?.execute_mask(rows, ctx).ok()?;
    Some(if is_null {
        GroupTruth {
            t: !&valid,
            f: valid,
        }
    } else {
        GroupTruth {
            t: valid.clone(),
            f: !&valid,
        }
    })
}

impl NodeBytecode {
    /// The vectorized group evaluator: the program over one row group's
    /// **encoded** key columns, `rows` long, as a boolean mask of the rows it
    /// holds on. `zone` supplies each key slot's group zone (the caller's
    /// [`NodeBytecode::zone_verdict`] cell) and `column` fetches a slot's
    /// encoded group array only when the zone did not settle it. `Ok(None)` =
    /// the program holds an operation outside the vocabulary, a bound `consts`
    /// does not carry, or a compare kernel that cannot answer — a decline,
    /// never an answer. The `settled` report names the key slots no column
    /// read was needed for.
    pub(crate) fn group_mask(
        &self,
        consts: &[Value],
        rows: usize,
        ctx: &mut ExecutionCtx,
        mut zone: impl FnMut(u16) -> Result<ZoneCell>,
        mut column: impl FnMut(u16) -> Result<Option<ArrayRef>>,
    ) -> Result<Option<GroupMask>> {
        let mut stack: Vec<Vector> = Vec::with_capacity(8);
        let mut arrays: Vec<Option<ArrayRef>> = vec![None; self.keys.len()];
        let mut kernels = 0usize;
        let mut pc = 0;
        while let Some(&op) = self.ops.get(pc) {
            pc += 1;
            match op {
                Op::LoadProp(slot) => stack.push(Vector::Prop {
                    slot,
                    zone: zone(slot)?,
                }),
                Op::LoadConst(index) => match consts.get(usize::from(index)) {
                    Some(value) => stack.push(Vector::Const(value.clone())),
                    None => return Ok(None),
                },
                Op::Binary(op) if columnar_compare(op) => {
                    let Some(right) = stack.pop() else {
                        return Ok(None);
                    };
                    let Some(left) = stack.pop() else {
                        return Ok(None);
                    };
                    // The zone map first: a comparison one side's facts settle
                    // answers every row without reading either column.
                    if let Some(truths) =
                        compare_truths(op, &vector_operand(&left), &vector_operand(&right))
                            .and_then(settled_truth)
                    {
                        stack.push(Vector::Truth(GroupTruth::constant(truths, rows)));
                        continue;
                    }
                    let sides = [
                        vector_side(left, &mut arrays, &mut column)?,
                        vector_side(right, &mut arrays, &mut column)?,
                    ];
                    let [Some(left), Some(right)] = sides else {
                        return Ok(None);
                    };
                    let Some(truth) = run_compare(&left, &right, op, rows, ctx) else {
                        return Ok(None);
                    };
                    kernels += 1;
                    stack.push(Vector::Truth(truth));
                }
                Op::Binary(op @ (BinaryOp::And | BinaryOp::Or)) => {
                    let Some(right) = pop_group_truth(&mut stack) else {
                        return Ok(None);
                    };
                    let Some(left) = pop_group_truth(&mut stack) else {
                        return Ok(None);
                    };
                    let (t, f) = if op == BinaryOp::And {
                        (&left.t & &right.t, &left.f | &right.f)
                    } else {
                        (&left.t | &right.t, &left.f & &right.f)
                    };
                    stack.push(Vector::Truth(GroupTruth { t, f }));
                }
                Op::Unary(op @ (UnaryOp::IsNull | UnaryOp::IsNotNull)) => {
                    let Some(value) = stack.pop() else {
                        return Ok(None);
                    };
                    let is_null = op == UnaryOp::IsNull;
                    match value {
                        Vector::Const(value) => {
                            let truth = if value.is_null() == is_null {
                                Truth::True
                            } else {
                                Truth::False
                            };
                            stack.push(Vector::Truth(GroupTruth::constant(truth, rows)));
                        }
                        Vector::Prop { slot, zone } => {
                            let operand = Operand::Prop(zone);
                            let truths = is_null_truths(&operand, is_null);
                            if let Some(truth) = settled_truth(truths) {
                                stack.push(Vector::Truth(GroupTruth::constant(truth, rows)));
                                continue;
                            }
                            let Some(array) = read_slot(slot, &mut arrays, &mut column)? else {
                                return Ok(None);
                            };
                            let Some(truth) = null_test(&array, is_null, rows, ctx) else {
                                return Ok(None);
                            };
                            stack.push(Vector::Truth(truth));
                        }
                        Vector::Truth(_) => return Ok(None),
                    }
                }
                Op::Unary(UnaryOp::Not) => {
                    let Some(truth) = pop_group_truth(&mut stack) else {
                        return Ok(None);
                    };
                    stack.push(Vector::Truth(GroupTruth {
                        t: truth.f,
                        f: truth.t,
                    }));
                }
                // The short-circuit skips an operand the left decides; the
                // mask combine answers the same rows (the decisive left forces
                // the result for exactly those rows), so the jump needs no arm.
                Op::JumpIfDecided { .. } => {}
                _ => return Ok(None),
            }
        }
        let Some(Vector::Truth(truth)) = stack.pop() else {
            return Ok(None);
        };
        if !stack.is_empty() {
            return Ok(None);
        }
        let settled = (0..self.keys.len())
            .filter(|&index| arrays[index].is_none())
            .map(|index| u16::try_from(index).expect("a key slot fits u16"))
            .collect();
        Ok(Some(GroupMask {
            keep: truth.t,
            settled,
            kernels,
        }))
    }
}

/// One stack slot as a comparison operand: a property's zone with no proven
/// bounds when the slot's column is not settled (`ZoneCell::any`, the widened
/// set that never prunes), a bound constant, or nothing for a mask.
fn vector_operand(value: &Vector) -> Operand {
    match value {
        Vector::Prop { zone, .. } => Operand::Prop(zone.clone()),
        Vector::Const(value) => Operand::Const(value.clone()),
        Vector::Truth(_) => Operand::Prop(ZoneCell::any()),
    }
}

/// One stack slot as a comparison side, fetching the encoded column an
/// unsettled property needs.
fn vector_side(
    value: Vector,
    arrays: &mut [Option<ArrayRef>],
    column: &mut dyn FnMut(u16) -> Result<Option<ArrayRef>>,
) -> Result<Option<Side>> {
    Ok(match value {
        Vector::Const(value) => Some(Side::Const(value)),
        Vector::Prop { slot, .. } => read_slot(slot, arrays, column)?.map(Side::Array),
        Vector::Truth(_) => None,
    })
}

/// One key slot's encoded group column, fetched at most once per group.
fn read_slot(
    slot: u16,
    arrays: &mut [Option<ArrayRef>],
    column: &mut dyn FnMut(u16) -> Result<Option<ArrayRef>>,
) -> Result<Option<ArrayRef>> {
    let index = usize::from(slot);
    if let Some(array) = &arrays[index] {
        return Ok(Some(array.clone()));
    }
    let Some(array) = column(slot)? else {
        return Ok(None);
    };
    arrays[index] = Some(array.clone());
    Ok(Some(array))
}

fn pop_group_truth(stack: &mut Vec<Vector>) -> Option<GroupTruth> {
    match stack.pop()? {
        Vector::Truth(truth) => Some(truth),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
