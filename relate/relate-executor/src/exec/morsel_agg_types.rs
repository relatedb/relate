//! Types and accumulators for the composable morsel aggregate sink (ADR-0730).

use std::collections::HashSet;
use std::sync::Arc;

use indexmap::IndexMap;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{classify_aggregate, var_prop_named, AggregateKind, Expr, Projection};
use relate_model::canonical_key::f64_exact_i64;
use relate_names::{NamedToken, PropKeyId, RelTypeId, SmallName};

use crate::distinct_set::DistinctSet;
use crate::eval::{expr_vars, extreme_offer, Aggregate, Extreme, SumAcc};
use crate::graph::PushedFold;
use crate::group_key::GroupKey;
use crate::hash_seed::{seeded_map, SeededMap};
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::row::Row;
use crate::store::ValueRef;

use super::agg_fold::{project_ranked_row, Rank};
use super::kernels::matcher::Chain;

#[derive(Clone, Copy, Debug)]
pub(crate) enum VarSlot {
    Node(usize),
    Rel(usize),
}

/// The chain's binding table in pattern order — the start
/// (`Node(0)`), then each hop `j`'s rel (`Rel(j)`) and target
/// (`Node(j + 1)`) — the one walk of "what the chain binds and where":
/// `resolve_var`'s lookup, the name set, and the sink's ordered bindings
/// all read it.
pub(super) fn chain_variables<'c>(
    chain: &'c Chain<'_>,
) -> impl Iterator<Item = (&'c SmallName, VarSlot)> {
    chain
        .start
        .pattern
        .variable
        .as_ref()
        .map(|var| (var, VarSlot::Node(0)))
        .into_iter()
        .chain(chain.hops.iter().enumerate().flat_map(|(j, hop)| {
            [
                hop.rel.variable.as_ref().map(|var| (var, VarSlot::Rel(j))),
                hop.target
                    .pattern
                    .variable
                    .as_ref()
                    .map(|var| (var, VarSlot::Node(j + 1))),
            ]
            .into_iter()
            .flatten()
        }))
}

/// The slot `name` binds at — its first occurrence in the binding table.
/// (A node and a relationship never share a name, so the table's
/// rel-before-target order within a hop answers every name exactly as a
/// target-first search would.)
pub(super) fn resolve_var(chain: &Chain<'_>, name: &SmallName) -> Option<VarSlot> {
    chain_variables(chain)
        .find(|(var, _)| *var == name)
        .map(|(_, slot)| slot)
}

pub(super) fn chain_var_names(chain: &Chain<'_>) -> HashSet<String> {
    chain_variables(chain)
        .map(|(var, _)| var.to_string())
        .collect()
}

#[derive(Clone, Debug)]
pub(super) enum KeySpec {
    Node(usize),
    NodeProp(usize, NamedToken<PropKeyId>),
    Rel(usize),
    /// Interned `type(r)` read by `RelId` (ADR-1049).
    RelType(usize),
}

/// Match `type(v)` where `v` is a chain-bound relationship variable, returning
/// its relationship slot.
fn var_rel_type(chain: &Chain<'_>, expr: &Expr) -> Option<usize> {
    let Expr::Variable(v) = crate::eval::unwrap_rel_type_expr(expr)? else {
        return None;
    };
    match resolve_var(chain, v)? {
        VarSlot::Rel(slot) => Some(slot),
        VarSlot::Node(_) => None,
    }
}

pub(super) fn classify_key(
    chain: &Chain<'_>,
    expr: &Expr,
    allow_rel_type: bool,
) -> Option<KeySpec> {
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
    } else if allow_rel_type {
        var_rel_type(chain, expr).map(KeySpec::RelType)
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
        prop: NamedToken<PropKeyId>,
        distinct: bool,
    },
    CountRel {
        slot: usize,
        distinct: bool,
    },
    /// `count(type(r))` / `count(DISTINCT type(r))` on interned `RelTypeId`s (ADR-1049).
    CountRelType {
        slot: usize,
        distinct: bool,
    },
    CountExpr {
        expr: Box<Expr>,
        distinct: bool,
    },
    SumNodeProp {
        slot: usize,
        prop: NamedToken<PropKeyId>,
        distinct: bool,
    },
    AvgNodeProp {
        slot: usize,
        prop: NamedToken<PropKeyId>,
        distinct: bool,
    },
    MinNodeProp {
        slot: usize,
        prop: NamedToken<PropKeyId>,
    },
    MaxNodeProp {
        slot: usize,
        prop: NamedToken<PropKeyId>,
    },
    CollectNode {
        slot: usize,
        distinct: bool,
    },
    CollectNodeProp {
        slot: usize,
        prop: NamedToken<PropKeyId>,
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
            | Self::CountRelType { distinct, .. }
            | Self::CountExpr { distinct, .. }
            | Self::SumNodeProp { distinct, .. }
            | Self::AvgNodeProp { distinct, .. }
            | Self::CollectNode { distinct, .. }
            | Self::CollectNodeProp { distinct, .. } => *distinct,
        }
    }

    /// Heap bytes owned by boxed `DistinctAcc` allocations created when
    /// constructing an `AggAccum` for this spec (0 for non-distinct or
    /// `HashSet`-backed specs).
    pub(super) fn boxed_distinct_bytes(&self) -> u64 {
        let boxed = matches!(
            self,
            Self::CountNodeProp { distinct: true, .. }
                | Self::CountExpr { distinct: true, .. }
                | Self::SumNodeProp { distinct: true, .. }
                | Self::AvgNodeProp { distinct: true, .. }
                | Self::CollectNode { distinct: true, .. }
                | Self::CollectNodeProp { distinct: true, .. }
        );
        if boxed {
            std::mem::size_of::<DistinctAcc>() as u64
        } else {
            0
        }
    }

    /// Whether this aggregate is any `count(...)` variant (including
    /// `count(*)`, `count(DISTINCT ...)`, and `count(n.prop)`).
    pub(super) fn is_count(&self) -> bool {
        matches!(
            self,
            Self::CountStar
                | Self::CountNode { .. }
                | Self::CountNodeProp { .. }
                | Self::CountRel { .. }
                | Self::CountRelType { .. }
        )
    }

    /// Whether this aggregate only counts matched rows without inspecting
    /// properties or distinct values (so `O(1)` degree counts can feed it
    /// directly, ADR-0739).
    pub(super) fn is_pure_count(&self) -> bool {
        matches!(
            self,
            Self::CountStar
                | Self::CountNode {
                    distinct: false,
                    ..
                }
                | Self::CountRel {
                    distinct: false,
                    ..
                }
        )
    }

    /// Whether per-worker partial accumulators can be merged deterministically
    /// across threads without distinct sets or order-sensitive list collection.
    pub(super) fn is_parallel_mergeable(&self) -> bool {
        match self {
            Self::CountStar | Self::MinNodeProp { .. } | Self::MaxNodeProp { .. } => true,
            Self::CountNode { distinct, .. }
            | Self::CountNodeProp { distinct, .. }
            | Self::CountRel { distinct, .. }
            | Self::CountRelType { distinct, .. }
            | Self::CountExpr { distinct, .. }
            | Self::SumNodeProp { distinct, .. }
            | Self::AvgNodeProp { distinct, .. } => !distinct,
            Self::CollectNode { .. } | Self::CollectNodeProp { .. } => false,
        }
    }
}

pub(super) fn classify_agg(
    chain: &Chain<'_>,
    expr: &Expr,
    allow_rel_type: bool,
) -> Option<AggSpec> {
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
                    } else if let Some(slot) =
                        allow_rel_type.then(|| var_rel_type(chain, arg)).flatten()
                    {
                        Some(AggSpec::CountRelType { slot, distinct })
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

/// A vacant group's seats: the count the memory landing is charged for, and
/// the factory that builds the accumulators only when a new group actually
/// opens (an existing group's probe allocates nothing).
pub(crate) struct SeatPlan<F> {
    pub count: usize,
    pub make: F,
}

/// One grouped seat table: the key-vector map, each entry carrying its
/// group's key values beside its accumulators.
pub(crate) type GroupedTable = IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>;

/// The one group-opening policy for a grouped seat table (`TableStorage`'s
/// `Grouped` shape): the scalar index for a single-key group, else the
/// keyed map probe; a vacant key lands its charge and builds its seats.
/// `keys_buf` is the caller's reusable key scratch — the row loop clears and
/// refills it, so an existing group's probe allocates nothing; only a vacant
/// key hands its buffer to the map and refills the scratch.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
pub(crate) fn open_group<F: FnOnce() -> Vec<AggAccum>>(
    groups: &mut GroupedTable,
    scalar_idx: Option<&mut SingleScalarIndex>,
    graph: &ExecGraph<'_>,
    retained: &mut RetainedTotal,
    key_vals: &[Value],
    keys_buf: &mut Vec<GroupKey>,
    seats: SeatPlan<F>,
) -> Result<usize> {
    if key_vals.len() == 1 {
        if let Some(sidx) = scalar_idx.as_deref() {
            if let Some(idx) = sidx.get(&key_vals[0]) {
                return Ok(idx);
            }
        }
    }
    keys_buf.clear();
    keys_buf.extend(key_vals.iter().map(GroupKey::new));
    if let Some(idx) = groups.get_index_of(keys_buf.as_slice()) {
        if let Some(sidx) = scalar_idx {
            if key_vals.len() == 1 {
                sidx.insert(&key_vals[0], idx);
            }
        }
        return Ok(idx);
    }
    retained.add_group_landing(
        graph,
        groups.len(),
        keys_buf,
        key_vals.len(),
        SeatShape::of::<AggAccum>(seats.count),
    )?;
    let keys = std::mem::replace(keys_buf, Vec::with_capacity(key_vals.len()));
    let (idx, _) = groups.insert_full(keys, (key_vals.to_vec(), (seats.make)()));
    if key_vals.len() == 1 {
        if let Some(sidx) = scalar_idx {
            sidx.insert(&groups[idx].0[0], idx);
        }
    }
    Ok(idx)
}

/// [`open_group`] entered by keys read in place from an encoded column: the
/// single-key probe answers a hit without building an owned [`Value`], so a
/// grouping key the store carries costs one probe per row, and only a
/// vacant group materializes its key. The group-open policy stays
/// [`open_group`]'s — this function only adds the borrowed entry.
#[cfg(feature = "vortex-store")]
pub(crate) fn open_group_ref<F: FnOnce() -> Vec<AggAccum>>(
    groups: &mut GroupedTable,
    scalar_idx: Option<&mut SingleScalarIndex>,
    graph: &ExecGraph<'_>,
    retained: &mut RetainedTotal,
    key_vals: &[ValueRef<'_>],
    keys_buf: &mut Vec<GroupKey>,
    seats: SeatPlan<F>,
) -> Result<usize> {
    if let [val] = key_vals {
        if let Some(sidx) = scalar_idx.as_deref() {
            if let Some(idx) = sidx.get_ref(val) {
                return Ok(idx);
            }
        }
    }
    let owned: Vec<Value> = key_vals.iter().map(ValueRef::to_owned).collect();
    open_group(groups, scalar_idx, graph, retained, &owned, keys_buf, seats)
}

#[derive(Default)]
pub(crate) struct DistinctAcc {
    pub(super) set: DistinctSet,
}

impl DistinctAcc {
    /// The one `bool` → optional-distinct-seed mapping the aggregate
    /// specs share — a `DISTINCT` spelling seeds the seen-set, a plain
    /// call keeps none — so the Sum, Avg and Collect constructions
    /// cannot drift apart on it. Boxed so non-distinct `AggAccum` seats
    /// stay compact.
    fn maybe(distinct: bool) -> Option<Box<Self>> {
        if distinct {
            Some(Box::default())
        } else {
            None
        }
    }
}

pub(crate) enum AggAccum {
    CountStar(i64),
    Count(i64),
    CountDistinctNode(HashSet<NodeId>),
    CountDistinctRel(HashSet<RelId>),
    CountDistinctRelType(HashSet<RelTypeId>),
    CountDistinctVal(Box<DistinctAcc>),
    Sum {
        acc: SumAcc,
        distinct: Option<Box<DistinctAcc>>,
    },
    Avg {
        acc: SumAcc,
        distinct: Option<Box<DistinctAcc>>,
    },
    Extreme {
        kind: Extreme,
        best: Option<Value>,
    },
    Collect {
        vals: Vec<Value>,
        distinct: Option<Box<DistinctAcc>>,
    },
}

impl AggAccum {
    /// Add `delta` matched bindings directly to a non-distinct count
    /// accumulator (ADR-0739).
    pub(crate) fn add_count(&mut self, delta: i64) -> Result<()> {
        match self {
            Self::CountStar(n) | Self::Count(n) => {
                *n = n
                    .checked_add(delta)
                    .ok_or_else(|| relate_core::Error::semantic("count overflow"))?;
                Ok(())
            }
            _ => unreachable!("add_count called on non-count AggAccum"),
        }
    }

    /// The accumulator's count value, for a `count`/`count(*)` seat — the
    /// shape a pushed count fold lands into (the physical count operator's
    /// read of its seat).
    pub(crate) fn count_value(&self) -> Option<i64> {
        match self {
            Self::CountStar(n) | Self::Count(n) => Some(*n),
            _ => None,
        }
    }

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
            AggSpec::CountRelType {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountRelType { distinct: true, .. } => {
                Self::CountDistinctRelType(HashSet::new())
            }
            AggSpec::CountNodeProp {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountNodeProp { distinct: true, .. }
            | AggSpec::CountExpr { distinct: true, .. } => Self::CountDistinctVal(Box::default()),
            AggSpec::CountExpr {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::SumNodeProp { distinct, .. } => Self::Sum {
                acc: SumAcc::new(Aggregate::Sum),
                distinct: DistinctAcc::maybe(*distinct),
            },
            AggSpec::AvgNodeProp { distinct, .. } => Self::Avg {
                acc: SumAcc::new(Aggregate::Avg),
                distinct: DistinctAcc::maybe(*distinct),
            },
            AggSpec::MinNodeProp { .. } => Self::Extreme {
                kind: Extreme::Min,
                best: None,
            },
            AggSpec::MaxNodeProp { .. } => Self::Extreme {
                kind: Extreme::Max,
                best: None,
            },
            AggSpec::CollectNode { distinct, .. } | AggSpec::CollectNodeProp { distinct, .. } => {
                Self::Collect {
                    vals: Vec::new(),
                    distinct: DistinctAcc::maybe(*distinct),
                }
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

    pub(super) fn offer_rel_type(
        &mut self,
        graph: &ExecGraph<'_>,
        tid: Option<RelTypeId>,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        let Some(tid) = tid else {
            return Ok(());
        };
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctRelType(set) => {
                if set.insert(tid) {
                    group_retained.add_bytes(graph, 8)?;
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
            Self::Extreme { kind, best } => {
                offer_extreme(best, *kind, val.clone(), group_retained, graph)?;
            }
            Self::Collect { vals, distinct } => {
                if let Some(d) = distinct {
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                }
                group_retained.add_owned(graph, val)?;
                let growth = crate::workspace::buffer_growth(
                    vals.len(),
                    vals.len() + 1,
                    std::mem::size_of::<Value>() as u64,
                );
                group_retained.add_bytes(graph, growth)?;
                vals.push(val.clone());
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Value> {
        match self {
            Self::CountStar(n) | Self::Count(n) => Ok(Value::Int(n)),
            Self::CountDistinctNode(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctRel(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctRelType(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctVal(acc) => Ok(Value::Int(acc.set.len() as i64)),
            Self::Sum { acc, .. } => acc.finish_sum(),
            Self::Avg { acc, .. } => acc.finish_avg(),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::Collect { vals, .. } => Value::checked_list(vals),
        }
    }

    /// Charge any owned value payload retained inside a parallel-mergeable
    /// accumulator when moving a newly-landed group from a worker's partial
    /// sink into the coordinator sink.
    pub(super) fn charge_moved_payload(
        &self,
        retained: &mut RetainedTotal,
        graph: &ExecGraph<'_>,
    ) -> Result<()> {
        if let Self::Extreme { best: Some(v), .. } = self {
            retained.add_owned(graph, v)?;
        }
        let boxed = match self {
            Self::CountDistinctVal(_)
            | Self::Sum {
                distinct: Some(_), ..
            }
            | Self::Avg {
                distinct: Some(_), ..
            }
            | Self::Collect {
                distinct: Some(_), ..
            } => std::mem::size_of::<DistinctAcc>() as u64,
            _ => 0,
        };
        if boxed > 0 {
            retained.add_bytes(graph, boxed)?;
        }
        Ok(())
    }

    /// Merge a partial accumulator into `self`.
    ///
    /// Note: `Collect` (non-distinct) is handled here solely for serial
    /// `SingleNode` post-merge (`finish_single_node`); parallel execution
    /// excludes `CollectNode` / `CollectNodeProp` via
    /// [`AggSpec::is_parallel_mergeable`] to preserve deterministic ordering.
    pub(super) fn merge_from(
        &mut self,
        other: Self,
        retained: &mut RetainedTotal,
        graph: &ExecGraph<'_>,
    ) -> Result<()> {
        match (self, other) {
            (Self::CountStar(a), Self::CountStar(b)) | (Self::Count(a), Self::Count(b)) => {
                *a = a
                    .checked_add(b)
                    .ok_or_else(|| relate_core::Error::semantic("count overflow"))?;
            }
            (
                Self::Sum {
                    acc: a,
                    distinct: None,
                },
                Self::Sum {
                    acc: b,
                    distinct: None,
                },
            ) => {
                a.merge(b, "sum")?;
            }
            (
                Self::Avg {
                    acc: a,
                    distinct: None,
                },
                Self::Avg {
                    acc: b,
                    distinct: None,
                },
            ) => {
                a.merge(b, "avg")?;
            }
            (
                Self::Extreme { kind: k1, best: a },
                Self::Extreme {
                    kind: k2,
                    best: Some(b_val),
                },
            ) => {
                debug_assert_eq!(k1, &k2);
                offer_extreme(a, *k1, b_val, retained, graph)?;
            }
            (Self::Extreme { .. }, Self::Extreme { best: None, .. }) => {}
            (
                Self::Collect {
                    vals: a,
                    distinct: None,
                },
                Self::Collect {
                    vals: b,
                    distinct: None,
                },
            ) => {
                let growth = crate::workspace::buffer_growth(
                    a.len(),
                    a.len() + b.len(),
                    std::mem::size_of::<Value>() as u64,
                );
                retained.add_bytes(graph, growth)?;
                a.extend(b);
            }
            _ => unreachable!("merge_from called on mismatched or distinct AggAccum variants"),
        }
        Ok(())
    }
}

impl AggAccum {
    /// Land one pushed fold's answer for one group into this seat — a count
    /// (`count(*)`, `count(n)`, `count(n.k)`'s non-null rows), an exact
    /// integer sum for `sum`/`avg`, or a `min`/`max` extremum — through the
    /// accumulator's own arithmetic. A seat of a different kind is the
    /// caller's contract violation and reports typed.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    pub(crate) fn land_pushed(&mut self, fold: &PushedFold) -> Result<()> {
        match fold {
            PushedFold::Count(count) => {
                let count = i64::try_from(*count)
                    .map_err(|_| relate_core::Error::internal("a pushed count exceeds i64"))?;
                if !matches!(self, Self::CountStar(_) | Self::Count(_)) {
                    return Err(relate_core::Error::internal(
                        "a pushed count landed in a non-count seat",
                    ));
                }
                self.add_count(count)
            }
            PushedFold::ExactSum { sum, n } => match self {
                Self::Sum { acc, distinct } | Self::Avg { acc, distinct } => {
                    if distinct.is_some() {
                        return Err(relate_core::Error::internal(
                            "a pushed sum landed in a distinct seat",
                        ));
                    }
                    acc.add_exact_sum(*sum, *n, "sum")
                }
                _ => Err(relate_core::Error::internal(
                    "a pushed sum landed in a non-sum seat",
                )),
            },
            PushedFold::Extreme { min, value } => {
                let Self::Extreme { kind, best } = self else {
                    return Err(relate_core::Error::internal(
                        "a pushed extremum landed in a non-extremum seat",
                    ));
                };
                if matches!(kind, Extreme::Min) != *min {
                    return Err(relate_core::Error::internal(
                        "a pushed extremum landed in the opposite seat",
                    ));
                }
                extreme_offer(best, *kind, value.clone(), Value::order_by_cmp);
                Ok(())
            }
        }
    }
}

fn offer_extreme(
    best: &mut Option<Value>,
    extreme: Extreme,
    val: Value,
    retained: &mut RetainedTotal,
    graph: &ExecGraph<'_>,
) -> Result<()> {
    let was_empty = best.is_none();
    extreme_offer(best, extreme, val, Value::order_by_cmp);
    if was_empty {
        if let Some(v) = best.as_ref() {
            retained.add_owned(graph, v)?;
        }
    }
    Ok(())
}

/// Finish one group's accumulators and project them beside `key_vals` into a
/// single output [`Row`].
///
/// Every `SinkStorage` and `TableStorage` finish path routes through this
/// helper (directly or via [`push_finished_group_rows`]).
pub(super) fn finish_accum_row(
    items: &[Projection],
    ranks: &[Rank],
    key_vals: &[Value],
    accs: Vec<AggAccum>,
) -> Result<Row> {
    let vals = accs
        .into_iter()
        .map(AggAccum::finish)
        .collect::<Result<Vec<Value>>>()?;
    Ok(project_ranked_row(items, ranks, key_vals, |a| {
        vals[a].clone()
    }))
}

/// Finish each `(key_vals, accs)` group into `out` via [`finish_accum_row`].
pub(super) fn push_finished_group_rows(
    items: &[Projection],
    ranks: &[Rank],
    groups: impl IntoIterator<Item = (Vec<Value>, Vec<AggAccum>)>,
    out: &mut Vec<Row>,
) -> Result<()> {
    let iter = groups.into_iter();
    out.reserve(iter.size_hint().0);
    for (key_vals, accs) in iter {
        out.push(finish_accum_row(items, ranks, &key_vals, accs)?);
    }
    Ok(())
}

/// Bounded borrowed-lookup side index for single-column `GROUP BY` on scalar
/// values (`Int` / integral `Float`, `String`, `Bool`, `Null`), matching
/// `GroupKey`'s exact equivalence relation (`1 ≡ 1.0`, `-0.0 ≡ 0`,
/// `null ≡ null`) without cloning `Value` or allocating `Vec<GroupKey>` on
/// cache hits. Shared by 0-hop (`morsel_agg_zero_hop_grouped`) and multi-hop
/// (`morsel_agg::SinkStorage::General`) grouped aggregation.
const MAX_SCALAR_INDEX_GROUPS: usize = 8_192;

pub(crate) struct SingleScalarIndex {
    ints: SeededMap<i64, usize>,
    strings: SeededMap<Arc<str>, usize>,
    bools: [Option<usize>; 2],
    null_slot: Option<usize>,
    entries: usize,
}

impl Default for SingleScalarIndex {
    fn default() -> Self {
        Self {
            ints: seeded_map(),
            strings: seeded_map(),
            bools: [None, None],
            null_slot: None,
            entries: 0,
        }
    }
}

impl SingleScalarIndex {
    #[inline]
    pub(crate) fn get(&self, val: &Value) -> Option<usize> {
        self.get_ref(&ValueRef::from(val))
    }

    /// The slot for a value read in place from a record: no owned
    /// [`Value`] built (a string probes by its `&str`). The one
    /// implementation of the scalar-equivalence policy; [`Self::get`]
    /// delegates here.
    #[inline]
    pub(super) fn get_ref(&self, val: &ValueRef<'_>) -> Option<usize> {
        match val {
            ValueRef::Null => self.null_slot,
            ValueRef::Bool(b) => self.bools[usize::from(*b)],
            ValueRef::Int(i) => self.ints.get(i).copied(),
            ValueRef::Float(f) if !f.is_nan() => {
                f64_exact_i64(*f).and_then(|i| self.ints.get(&i).copied())
            }
            ValueRef::Str(s) => self.strings.get(&**s).copied(),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn insert(&mut self, val: &Value, idx: usize) {
        if self.entries >= MAX_SCALAR_INDEX_GROUPS {
            return;
        }
        let inserted = match val {
            Value::Null => self.null_slot.replace(idx).is_none(),
            Value::Bool(b) => self.bools[usize::from(*b)].replace(idx).is_none(),
            Value::Int(i) => self.ints.insert(*i, idx).is_none(),
            Value::Float(f) if !f.is_nan() => {
                f64_exact_i64(*f).is_some_and(|i| self.ints.insert(i, idx).is_none())
            }
            Value::String(s) => self.strings.insert(Arc::clone(s), idx).is_none(),
            _ => false,
        };
        if inserted {
            self.entries += 1;
        }
    }
}
