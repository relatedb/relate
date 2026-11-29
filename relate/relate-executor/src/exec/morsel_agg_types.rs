//! Types and accumulators for the composable morsel aggregate sink (ADR-0730).

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{classify_aggregate, var_prop_named, AggregateKind, Expr};
use relate_names::{NamedToken, SmallName};

use crate::distinct_set::DistinctSet;
use crate::eval::{eval, expr_vars, extreme_offer, Extreme, SumAcc};
use crate::overlay::{ExecGraph, RetainedTotal};
use crate::pattern_walk::{bind_node_stub, bind_rel_stub};
use crate::row::Row;

use super::kernels::matcher::Chain;

#[derive(Clone, Copy, Debug)]
pub(super) enum VarSlot {
    Node(usize),
    Rel(usize),
}

pub(super) fn resolve_var(chain: &Chain<'_>, name: &SmallName) -> Option<VarSlot> {
    if chain.start.pattern.variable.as_ref() == Some(name) {
        return Some(VarSlot::Node(0));
    }
    for (j, hop) in chain.hops.iter().enumerate() {
        if hop.target.pattern.variable.as_ref() == Some(name) {
            return Some(VarSlot::Node(j + 1));
        }
        if hop.rel.variable.as_ref() == Some(name) {
            return Some(VarSlot::Rel(j));
        }
    }
    None
}

pub(super) fn chain_var_names(chain: &Chain<'_>) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Some(v) = chain.start.pattern.variable.as_ref() {
        names.insert(v.to_string());
    }
    for hop in &chain.hops {
        if let Some(v) = hop.target.pattern.variable.as_ref() {
            names.insert(v.to_string());
        }
        if let Some(v) = hop.rel.variable.as_ref() {
            names.insert(v.to_string());
        }
    }
    names
}

#[derive(Clone, Debug)]
pub(super) enum KeySpec {
    Node(usize),
    NodeProp(usize, NamedToken),
    Rel(usize),
}

pub(super) fn classify_key(chain: &Chain<'_>, expr: &Expr) -> Option<KeySpec> {
    if let Expr::Variable(v) = expr {
        match resolve_var(chain, v)? {
            VarSlot::Node(slot) => Some(KeySpec::Node(slot)),
            VarSlot::Rel(slot) => Some(KeySpec::Rel(slot)),
        }
    } else if let Some((var, prop)) = var_prop_named(expr) {
        match resolve_var(chain, var)? {
            VarSlot::Node(slot) => Some(KeySpec::NodeProp(slot, prop)),
            VarSlot::Rel(_) => None,
        }
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub(super) enum AggSpec {
    CountStar,
    CountNode {
        slot: usize,
        distinct: bool,
    },
    CountNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    CountRel {
        slot: usize,
        distinct: bool,
    },
    CountExpr {
        expr: Box<Expr>,
        distinct: bool,
    },
    SumNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    AvgNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    MinNodeProp {
        slot: usize,
        prop: NamedToken,
    },
    MaxNodeProp {
        slot: usize,
        prop: NamedToken,
    },
    CollectNode {
        slot: usize,
        distinct: bool,
    },
    CollectNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
}

impl AggSpec {
    pub(super) fn is_distinct(&self) -> bool {
        match self {
            Self::CountStar | Self::MinNodeProp { .. } | Self::MaxNodeProp { .. } => false,
            Self::CountNode { distinct, .. }
            | Self::CountNodeProp { distinct, .. }
            | Self::CountRel { distinct, .. }
            | Self::CountExpr { distinct, .. }
            | Self::SumNodeProp { distinct, .. }
            | Self::AvgNodeProp { distinct, .. }
            | Self::CollectNode { distinct, .. }
            | Self::CollectNodeProp { distinct, .. } => *distinct,
        }
    }
}

pub(super) fn classify_agg(chain: &Chain<'_>, expr: &Expr) -> Option<AggSpec> {
    match expr {
        Expr::CountStar => Some(AggSpec::CountStar),
        Expr::Function {
            name,
            distinct,
            args,
        } => {
            let kind = name.with_str(classify_aggregate)?;
            let distinct = *distinct;
            match (kind, args.as_slice()) {
                (AggregateKind::Count, [arg]) => {
                    if let Expr::Variable(v) = arg {
                        match resolve_var(chain, v)? {
                            VarSlot::Node(slot) => Some(AggSpec::CountNode { slot, distinct }),
                            VarSlot::Rel(slot) => Some(AggSpec::CountRel { slot, distinct }),
                        }
                    } else if let Some((var, prop)) = var_prop_named(arg) {
                        let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                            return None;
                        };
                        Some(AggSpec::CountNodeProp {
                            slot,
                            prop,
                            distinct,
                        })
                    } else {
                        let chain_names = chain_var_names(chain);
                        let mut used = HashSet::new();
                        expr_vars(arg, &mut used);
                        if used.iter().all(|var| chain_names.contains(var)) {
                            Some(AggSpec::CountExpr {
                                expr: Box::new(arg.clone()),
                                distinct,
                            })
                        } else {
                            None
                        }
                    }
                }
                (AggregateKind::Sum, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::SumNodeProp {
                        slot,
                        prop,
                        distinct,
                    })
                }
                (AggregateKind::Avg, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::AvgNodeProp {
                        slot,
                        prop,
                        distinct,
                    })
                }
                (AggregateKind::Min, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::MinNodeProp { slot, prop })
                }
                (AggregateKind::Max, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::MaxNodeProp { slot, prop })
                }
                (AggregateKind::Collect, [arg]) => {
                    if let Expr::Variable(v) = arg {
                        let VarSlot::Node(slot) = resolve_var(chain, v)? else {
                            return None;
                        };
                        Some(AggSpec::CollectNode { slot, distinct })
                    } else if let Some((var, prop)) = var_prop_named(arg) {
                        let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                            return None;
                        };
                        Some(AggSpec::CollectNodeProp {
                            slot,
                            prop,
                            distinct,
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct DistinctAcc {
    pub(super) set: DistinctSet,
}

pub(super) enum AggAccum {
    CountStar(i64),
    Count(i64),
    CountDistinctNode(HashSet<NodeId>),
    CountDistinctRel(HashSet<RelId>),
    CountDistinctVal(DistinctAcc),
    Sum {
        acc: SumAcc,
        distinct: Option<DistinctAcc>,
    },
    Avg {
        acc: SumAcc,
        distinct: Option<DistinctAcc>,
    },
    Min(Option<Value>),
    Max(Option<Value>),
    Collect(Vec<Value>),
    CollectDistinct(DistinctAcc, Vec<Value>),
}

impl AggAccum {
    pub(super) fn new(spec: &AggSpec) -> Self {
        match spec {
            AggSpec::CountStar => Self::CountStar(0),
            AggSpec::CountNode {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountNode { distinct: true, .. } => Self::CountDistinctNode(HashSet::new()),
            AggSpec::CountRel {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountRel { distinct: true, .. } => Self::CountDistinctRel(HashSet::new()),
            AggSpec::CountNodeProp {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountNodeProp { distinct: true, .. }
            | AggSpec::CountExpr { distinct: true, .. } => {
                Self::CountDistinctVal(DistinctAcc::default())
            }
            AggSpec::CountExpr {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::SumNodeProp { distinct, .. } => Self::Sum {
                acc: SumAcc::new(),
                distinct: if *distinct {
                    Some(DistinctAcc::default())
                } else {
                    None
                },
            },
            AggSpec::AvgNodeProp { distinct, .. } => Self::Avg {
                acc: SumAcc::new(),
                distinct: if *distinct {
                    Some(DistinctAcc::default())
                } else {
                    None
                },
            },
            AggSpec::MinNodeProp { .. } => Self::Min(None),
            AggSpec::MaxNodeProp { .. } => Self::Max(None),
            AggSpec::CollectNode {
                distinct: false, ..
            }
            | AggSpec::CollectNodeProp {
                distinct: false, ..
            } => Self::Collect(Vec::new()),
            AggSpec::CollectNode { distinct: true, .. }
            | AggSpec::CollectNodeProp { distinct: true, .. } => {
                Self::CollectDistinct(DistinctAcc::default(), Vec::new())
            }
        }
    }

    pub(super) fn offer_node(
        &mut self,
        graph: &ExecGraph<'_>,
        id: NodeId,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctNode(set) => {
                if set.insert(id) {
                    group_retained.add_bytes(graph, 16)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn offer_rel(
        &mut self,
        graph: &ExecGraph<'_>,
        id: RelId,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctRel(set) => {
                if set.insert(id) {
                    group_retained.add_bytes(graph, 16)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn offer_val(
        &mut self,
        graph: &ExecGraph<'_>,
        val: &Value,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        if val.is_null() {
            return Ok(());
        }
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctVal(acc) => {
                let payload = crate::workspace::owned_heap(val);
                if acc.set.insert_value(val)? {
                    group_retained.add_bytes(graph, payload)?;
                }
            }
            Self::Sum { acc, distinct } => {
                if let Some(d) = distinct {
                    let payload = crate::workspace::owned_heap(val);
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                    group_retained.add_bytes(graph, payload)?;
                }
                acc.offer(val, "sum")?;
            }
            Self::Avg { acc, distinct } => {
                if let Some(d) = distinct {
                    let payload = crate::workspace::owned_heap(val);
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                    group_retained.add_bytes(graph, payload)?;
                }
                acc.offer(val, "avg")?;
            }
            Self::Min(best) => {
                let was_empty = best.is_none();
                extreme_offer(best, Extreme::Min, val.clone(), Value::order_by_cmp);
                if was_empty {
                    group_retained.add_owned(graph, val)?;
                }
            }
            Self::Max(best) => {
                let was_empty = best.is_none();
                extreme_offer(best, Extreme::Max, val.clone(), Value::order_by_cmp);
                if was_empty {
                    group_retained.add_owned(graph, val)?;
                }
            }
            Self::Collect(vals) => {
                group_retained.add_owned(graph, val)?;
                group_retained.add_bytes(graph, std::mem::size_of::<Value>() as u64)?;
                vals.push(val.clone());
            }
            Self::CollectDistinct(d, vals) => {
                if d.set.insert_value(val)? {
                    group_retained.add_owned(graph, val)?;
                    group_retained.add_bytes(graph, std::mem::size_of::<Value>() as u64)?;
                    vals.push(val.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Value> {
        match self {
            Self::CountStar(n) | Self::Count(n) => Ok(Value::Int(n)),
            Self::CountDistinctNode(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctRel(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctVal(acc) => Ok(Value::Int(acc.set.len() as i64)),
            Self::Sum { acc, .. } => Ok(acc.finish_sum()),
            Self::Avg { acc, .. } => acc.finish_avg(),
            Self::Min(best) => Ok(best.unwrap_or(Value::Null)),
            Self::Max(best) => Ok(best.unwrap_or(Value::Null)),
            Self::Collect(vals) => Value::checked_list(vals),
            Self::CollectDistinct(_, vals) => Value::checked_list(vals),
        }
    }

    pub(super) fn merge_from(
        &mut self,
        other: Self,
        retained: &mut RetainedTotal,
        graph: &ExecGraph<'_>,
    ) -> Result<()> {
        match (self, other) {
            (Self::CountStar(a), Self::CountStar(b)) => {
                *a += b;
            }
            (Self::Count(a), Self::Count(b)) => {
                *a += b;
            }
            (Self::Sum { acc: a, .. }, Self::Sum { acc: b, .. }) => {
                a.merge(b, "sum")?;
            }
            (Self::Avg { acc: a, .. }, Self::Avg { acc: b, .. }) => {
                a.merge(b, "avg")?;
            }
            (Self::Min(a), Self::Min(Some(b_val))) => {
                let was_empty = a.is_none();
                extreme_offer(a, Extreme::Min, b_val, Value::order_by_cmp);
                if was_empty {
                    if let Some(v) = a.as_ref() {
                        retained.add_owned(graph, v)?;
                    }
                }
            }
            (Self::Min(_), Self::Min(None)) => {}
            (Self::Max(a), Self::Max(Some(b_val))) => {
                let was_empty = a.is_none();
                extreme_offer(a, Extreme::Max, b_val, Value::order_by_cmp);
                if was_empty {
                    if let Some(v) = a.as_ref() {
                        retained.add_owned(graph, v)?;
                    }
                }
            }
            (Self::Max(_), Self::Max(None)) => {}
            (Self::Collect(a), Self::Collect(b)) => {
                a.extend(b);
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct FeedCtx<'a> {
    pub(super) graph: &'a ExecGraph<'a>,
    pub(super) chain: &'a Chain<'a>,
    pub(super) params: &'a BTreeMap<String, Value>,
    pub(super) agg_specs: &'a [AggSpec],
    pub(super) scratch_aggs: &'a [Vec<Option<Value>>],
}

pub(super) fn feed_aggs(
    ctx: &FeedCtx<'_>,
    chunk: &super::morsel_pipeline::MorselChunk,
    r: usize,
    aggs: &mut [AggAccum],
    group_retained: &mut RetainedTotal,
) -> Result<()> {
    for (idx, spec) in ctx.agg_specs.iter().enumerate() {
        match spec {
            AggSpec::CountStar => {
                if let AggAccum::CountStar(n) = &mut aggs[idx] {
                    *n += 1;
                }
            }
            AggSpec::CountNode { slot, .. } => {
                let id = chunk.nodes[*slot][r];
                aggs[idx].offer_node(ctx.graph, id, group_retained)?;
            }
            AggSpec::CountRel { slot, .. } => {
                let id = chunk.rels[*slot][r];
                aggs[idx].offer_rel(ctx.graph, id, group_retained)?;
            }
            AggSpec::CollectNode { slot, .. } => {
                let id = chunk.nodes[*slot][r];
                let stub = bind_node_stub(ctx.graph, id);
                aggs[idx].offer_val(ctx.graph, &stub, group_retained)?;
            }
            AggSpec::CountNodeProp { .. }
            | AggSpec::SumNodeProp { .. }
            | AggSpec::AvgNodeProp { .. }
            | AggSpec::MinNodeProp { .. }
            | AggSpec::MaxNodeProp { .. }
            | AggSpec::CollectNodeProp { .. } => {
                let val = ctx.scratch_aggs[idx][r].as_ref().unwrap_or(&Value::Null);
                aggs[idx].offer_val(ctx.graph, val, group_retained)?;
            }
            AggSpec::CountExpr { expr, .. } => {
                let mut scratch_row = Row::new();
                if let Some(v) = ctx.chain.start.pattern.variable.as_ref() {
                    scratch_row.insert(v.to_string(), bind_node_stub(ctx.graph, chunk.nodes[0][r]));
                }
                for (j, hop) in ctx.chain.hops.iter().enumerate() {
                    if let Some(v) = hop.rel.variable.as_ref() {
                        scratch_row
                            .insert(v.to_string(), bind_rel_stub(ctx.graph, chunk.rels[j][r]));
                    }
                    if let Some(v) = hop.target.pattern.variable.as_ref() {
                        scratch_row.insert(
                            v.to_string(),
                            bind_node_stub(ctx.graph, chunk.nodes[j + 1][r]),
                        );
                    }
                }
                let val = eval(ctx.graph, &scratch_row, expr, ctx.params)?;
                aggs[idx].offer_val(ctx.graph, &val, group_retained)?;
            }
        }
    }
    Ok(())
}
