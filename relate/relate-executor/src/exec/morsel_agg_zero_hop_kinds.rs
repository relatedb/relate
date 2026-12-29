//! The 0-hop aggregate lane's operands and their classification: one
//! grouping key's / aggregate argument's operand shape (a star, the node,
//! `id(n)`, a property, a guarded `substring`, the per-row key count
//! `size(keys(var))`, or a general expression) and the aggregate kinds the
//! lane admits. Split from the lane's execution so the batch fold and the
//! pushed store fold share one vocabulary.

use relate_ir::{classify_aggregate, var_prop_named, AggregateKind, Expr};
use relate_names::{NamedToken, PropKeyId, SmallName};

use crate::eval::{is_agg_expr, named_call, Aggregate, Extreme, SumAcc};
use crate::exec::AggAccum;

/// One 0-hop operand shared by grouping keys and aggregate arguments.
pub(super) enum ZeroHopOperand<'a> {
    Star,
    Node,
    /// Bare `id(var)` call on the scanned node variable: evaluated directly
    /// from `NodeId` without materializing `Arc<Node>` or a `Row` (REL8-3252).
    NodeId,
    Prop(NamedToken<PropKeyId>),
    /// `substring(var.prop, start[, length])` with non-negative integer
    /// literals: the guarded fold slices the record's string in place and
    /// probes the group index by the slice. `expr` is the same call for the
    /// general evaluator.
    Substring {
        prop: NamedToken<PropKeyId>,
        start: usize,
        /// `None` for the two-argument spelling (to the end of the text).
        len: Option<usize>,
        expr: &'a Expr,
    },
    /// `size(keys(var))` / `size(keys(properties(var)))` over the scanned
    /// node: the per-row property-key count the attached store's fold
    /// answers from its carried columns' validity plus the residual
    /// record, with no per-row property map. `expr` is the same call for
    /// the general evaluator, the fold's fallback.
    KeysCount {
        expr: &'a Expr,
    },
    Expr(&'a Expr),
}

impl ZeroHopOperand<'_> {
    pub(super) fn prop_token(&self) -> Option<&NamedToken<PropKeyId>> {
        match self {
            Self::Prop(p) => Some(p),
            _ => None,
        }
    }

    /// The property column a grouping key reads: a bare property, or the
    /// property a literal `substring` slices. The attached store's pushed
    /// fold reads these keys from its encoded columns, never per row.
    pub(super) fn key_prop(&self) -> Option<&NamedToken<PropKeyId>> {
        match self {
            Self::Prop(p) | Self::Substring { prop: p, .. } => Some(p),
            _ => None,
        }
    }

    pub(super) fn needs_row(&self) -> bool {
        matches!(
            self,
            Self::Expr(_) | Self::Substring { .. } | Self::KeysCount { .. }
        )
    }
}

pub(super) struct ZeroHopAgg<'a> {
    pub(super) kind: AggregateKind,
    pub(super) operand: ZeroHopOperand<'a>,
}

impl ZeroHopAgg<'_> {
    pub(super) fn new_accum(&self) -> AggAccum {
        match self.kind {
            AggregateKind::Count if matches!(self.operand, ZeroHopOperand::Star) => {
                AggAccum::CountStar(0)
            }
            AggregateKind::Count => AggAccum::Count(0),
            AggregateKind::Sum => AggAccum::Sum {
                acc: SumAcc::new(Aggregate::Sum),
                distinct: None,
            },
            AggregateKind::Avg => AggAccum::Avg {
                acc: SumAcc::new(Aggregate::Avg),
                distinct: None,
            },
            AggregateKind::Min => AggAccum::Extreme {
                kind: Extreme::Min,
                best: None,
            },
            AggregateKind::Max => AggAccum::Extreme {
                kind: Extreme::Max,
                best: None,
            },
            _ => unreachable!("classify_zero_hop_agg only admits Count/Sum/Avg/Min/Max"),
        }
    }
}

pub(super) fn classify_operand<'a>(expr: &'a Expr, var: Option<&SmallName>) -> ZeroHopOperand<'a> {
    if let Some(v) = var {
        if let Expr::Variable(name) = expr {
            if name == v {
                return ZeroHopOperand::Node;
            }
        }
        if relate_ir::id_call_variable(expr) == Some(v) {
            return ZeroHopOperand::NodeId;
        }
        if let Some((owner, prop)) = var_prop_named(expr) {
            if owner == v {
                return ZeroHopOperand::Prop(prop);
            }
        }
        if let Some((prop, start, len)) = literal_substring(expr, v) {
            return ZeroHopOperand::Substring {
                prop,
                start,
                len,
                expr,
            };
        }
        if key_count_expr(expr, v) {
            return ZeroHopOperand::KeysCount { expr };
        }
    }
    ZeroHopOperand::Expr(expr)
}

/// `size(keys(<var>))` / `size(keys(properties(<var>)))` over the scanned
/// node variable: the per-row property-key count (the store fold's
/// `KeyCount` operand). `false` for every other expression — the general
/// evaluator's.
fn key_count_expr(expr: &Expr, var: &SmallName) -> bool {
    let Some(size_args) = named_call(expr, "size", 1) else {
        return false;
    };
    let Some(keys_args) = named_call(&size_args[0], "keys", 1) else {
        return false;
    };
    match &keys_args[0] {
        Expr::Variable(owner) => owner == var,
        other => named_call(other, "properties", 1).is_some_and(|args| match &args[0] {
            Expr::Variable(owner) => owner == var,
            _ => false,
        }),
    }
}

/// `substring(var.prop, start[, length])` over `var` with integer literal
/// bounds the builtin accepts (`0..=i32::MAX`); anything else is the
/// general evaluator's, including its range errors.
fn literal_substring(
    expr: &Expr,
    var: &SmallName,
) -> Option<(NamedToken<PropKeyId>, usize, Option<usize>)> {
    let args = named_call(expr, "substring", 3).or_else(|| named_call(expr, "substring", 2))?;
    let (owner, prop) = var_prop_named(&args[0])?;
    let bound = |e: &Expr| match e {
        Expr::Int(n) if (0..=i64::from(i32::MAX)).contains(n) => usize::try_from(*n).ok(),
        _ => None,
    };
    let start = bound(&args[1])?;
    let len = match args.get(2) {
        Some(e) => Some(bound(e)?),
        None => None,
    };
    (owner == var).then_some((prop, start, len))
}

/// Whether every grouping key reads one property column — the shape the
/// attached store's pushed fold answers from its encoded key columns, never
/// per row. `false` for an ungrouped fold.
pub(super) fn column_keyed(keys: &[ZeroHopOperand<'_>]) -> bool {
    !keys.is_empty() && keys.iter().all(|key| key.key_prop().is_some())
}

/// How the executor maps one carried-column cell the store answered to the
/// group's Cypher key: the property itself, its literal `substring`, or an
/// expression whose only reads of the scanned variable are properties of
/// that same column.
#[cfg(feature = "vortex-store")]
pub(super) enum ColumnKey<'a> {
    Prop,
    Substring { start: usize, len: Option<usize> },
    Expr(&'a Expr),
}

/// One grouping key's carried column, when the store can group by its
/// encoded cells: a bare property, its literal `substring`, or a
/// single-property expression over the scanned variable. Every other key
/// shape (`id(n)`, `labels(n)`, a multi-property expression, multiple keys)
/// stays on the store's dense/value folds or the lane's per-row reads.
#[cfg(feature = "vortex-store")]
pub(super) fn column_key<'a>(
    keys: &'a [ZeroHopOperand<'a>],
    var: Option<&SmallName>,
) -> Option<(NamedToken<PropKeyId>, ColumnKey<'a>)> {
    let [key] = keys else {
        return None;
    };
    match key {
        ZeroHopOperand::Prop(prop) => Some((prop.clone(), ColumnKey::Prop)),
        ZeroHopOperand::Substring {
            prop, start, len, ..
        } => Some((
            prop.clone(),
            ColumnKey::Substring {
                start: *start,
                len: *len,
            },
        )),
        ZeroHopOperand::Expr(expr) => {
            single_property_expr(expr, var?).map(|prop| (prop, ColumnKey::Expr(expr)))
        }
        ZeroHopOperand::Star
        | ZeroHopOperand::Node
        | ZeroHopOperand::NodeId
        | ZeroHopOperand::KeysCount { .. } => None,
    }
}

/// The one property `expr` reads off `var` when every use of `var` in the
/// expression is a property access of that same key: the executor evaluates
/// such a key from a single answered cell (the cell as the variable's only
/// property), exactly as the row evaluator would read it.
#[cfg(feature = "vortex-store")]
fn single_property_expr(expr: &Expr, var: &SmallName) -> Option<NamedToken<PropKeyId>> {
    if relate_ir::single_var_of(expr)? != *var {
        return None;
    }
    let mut variable_uses = 0usize;
    let mut property_uses = 0usize;
    let mut prop: Option<NamedToken<PropKeyId>> = None;
    let mut distinct_keys = false;
    expr.visit(&mut |node| {
        if let Expr::Variable(name) = node {
            if name == var {
                variable_uses += 1;
            }
        }
        if let Some((owner, token)) = var_prop_named(node) {
            if owner == var {
                property_uses += 1;
                match &prop {
                    None => prop = Some(token),
                    Some(seen) if *seen == token => {}
                    Some(_) => distinct_keys = true,
                }
            }
        }
    });
    // Every use of `var` is one of the property accesses, all reading the
    // same key: a bare `var` (e.g. `toString(n)`), a dynamic property or a
    // second key declines.
    if distinct_keys || property_uses == 0 || variable_uses != property_uses {
        return None;
    }
    prop
}

pub(super) fn classify_zero_hop_agg<'a>(
    expr: &'a Expr,
    var: Option<&SmallName>,
) -> Option<ZeroHopAgg<'a>> {
    match expr {
        Expr::CountStar => Some(ZeroHopAgg {
            kind: AggregateKind::Count,
            operand: ZeroHopOperand::Star,
        }),
        Expr::Function {
            name,
            args,
            distinct,
        } => {
            if *distinct || args.len() != 1 {
                return None;
            }
            let kind = name.with_str(classify_aggregate)?;
            if !matches!(
                kind,
                AggregateKind::Count
                    | AggregateKind::Sum
                    | AggregateKind::Avg
                    | AggregateKind::Min
                    | AggregateKind::Max
            ) {
                return None;
            }
            let arg = &args[0];
            if is_agg_expr(arg) {
                return None;
            }
            let operand = classify_operand(arg, var);
            // Non-count aggregates over a bare node variable decline to the
            // general evaluator's typed error path.
            if kind != AggregateKind::Count && matches!(operand, ZeroHopOperand::Node) {
                return None;
            }
            // `id(n)` is never null for any matched node, so `count(id(n))`
            // counts every surviving row directly without evaluating a Value.
            let operand =
                if kind == AggregateKind::Count && matches!(operand, ZeroHopOperand::NodeId) {
                    ZeroHopOperand::Star
                } else {
                    operand
                };
            Some(ZeroHopAgg { kind, operand })
        }
        _ => None,
    }
}
