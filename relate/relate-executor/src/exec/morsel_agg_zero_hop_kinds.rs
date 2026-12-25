//! The 0-hop aggregate lane's operands and their classification: one
//! grouping key's / aggregate argument's operand shape (a star, the node,
//! `id(n)`, a property, a guarded `substring`, or a general expression) and
//! the aggregate kinds the lane admits. Split from the lane's execution so
//! the batch fold and the pushed store fold share one vocabulary.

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
    Expr(&'a Expr),
}

impl ZeroHopOperand<'_> {
    pub(super) fn prop_token(&self) -> Option<&NamedToken<PropKeyId>> {
        match self {
            Self::Prop(p) => Some(p),
            _ => None,
        }
    }

    pub(super) fn needs_row(&self) -> bool {
        matches!(self, Self::Expr(_) | Self::Substring { .. })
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
    }
    ZeroHopOperand::Expr(expr)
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
