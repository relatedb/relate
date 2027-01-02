//! Physical lowering for [`PhysicalOp::DistinctKeyScan`] (ADR-1083 S5):
//!
//! - Ordered distinct facets:
//!   `MATCH (n:L) [WHERE <n.k predicates>] RETURN DISTINCT n.k [AS alias]
//!    ORDER BY n.k|alias [ASC|DESC] [SKIP s] [LIMIT l]`
//!   → `ChooseAccess { preferred: Limit(Project(DistinctKeyScan | Concat[DistinctKeyScan, SlotLimit(1, null_scan)])), fallback: Project(TopK(Distinct(NodeScan))) }`.
//! - Distinct property counts:
//!   `MATCH (n:L) [WHERE <n.k predicates>] RETURN count(DISTINCT n.k)`
//!   → `ChooseAccess { preferred: Aggregate([Count], DistinctKeyScan), fallback: Aggregate([CountDistinct], NodeScan) }`.
//!
//! `DistinctKeyScan` is only emitted when every pattern entry and `WHERE`
//! conjunct depends solely on `(node_var, key)` (a predicate on another
//! property could reject the key's chosen representative while another node
//! with the same key passes) and `!node.force_scan` (`USING SCAN` prunes the
//! index arm).

use relate_ir::{rejects_null_property, AggregateKind, Expr, NodePattern, OrderItem, Projection};
use relate_names::{NamedToken, PropKeyId, SmallName};

use super::compile::{
    compile_node_projections, parse_page_bounds, project_and_page, resolved_prop,
    schema_has_range_index, CompiledResiduals,
};
use super::plan::{OpenGuard, OrderedWindow, PhysicalAgg, PhysicalExpr, PhysicalOp, PhysicalPlan};
use crate::eval::bytecode::NodeBytecode;
use crate::graph::{Extremum, SchemaSnapshot};

/// Everything [`compile_distinct_plan`] needs for an ordered `RETURN DISTINCT`
/// statement.
pub(super) struct DistinctShape<'a> {
    pub(super) node: &'a NodePattern,
    pub(super) label: Option<&'a str>,
    pub(super) entries: Vec<(NamedToken<PropKeyId>, &'a Expr)>,
    pub(super) conjuncts: Vec<&'a Expr>,
    pub(super) items: &'a [Projection],
    pub(super) order: &'a [OrderItem],
    pub(super) skip: Option<&'a Expr>,
    pub(super) limit: Option<&'a Expr>,
    pub(super) pattern_prop_params: Vec<Box<str>>,
}

/// True when `expr` is deterministic and reads no node state other than
/// `var.key`. On a single-family (`Int` or `String`) RANGE index bucket, every
/// node in the bucket has the exact same `var.key` value, so filtering the
/// bucket's single representative is exact.
fn expr_only_reads_prop(expr: &Expr, var: &SmallName, key: &SmallName) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Parameter(_)
        | Expr::RuntimeValue(_) => true,
        Expr::Property {
            expr: inner,
            key: k,
            ..
        } => matches!(inner.as_ref(), Expr::Variable(v) if v == var) && k == key,
        Expr::Unary { expr: e, .. } => expr_only_reads_prop(e, var, key),
        Expr::Binary { left, right, .. } => {
            expr_only_reads_prop(left, var, key) && expr_only_reads_prop(right, var, key)
        }
        Expr::List(items) => items.iter().all(|e| expr_only_reads_prop(e, var, key)),
        _ => false,
    }
}

fn filters_only_read_prop(
    entries: &[(NamedToken<PropKeyId>, &Expr)],
    conjuncts: &[&Expr],
    var: &SmallName,
    key: &SmallName,
) -> bool {
    entries
        .iter()
        .all(|(k, v)| k.0 == *key && expr_only_reads_prop(v, var, key))
        && conjuncts.iter().all(|c| expr_only_reads_prop(c, var, key))
}

fn build_window(
    var: &SmallName,
    key: &SmallName,
    conjuncts: &[&Expr],
) -> Option<Box<OrderedWindow>> {
    (!conjuncts.is_empty()).then(|| {
        Box::new(OrderedWindow {
            var: var.clone(),
            key_name: key.clone(),
            conjuncts: conjuncts.iter().map(|c| (*c).clone()).collect(),
        })
    })
}

/// Whether `order_item` orders by the single projected `var.key` (either via
/// `var.key` itself or via the projection's output name/alias, which the
/// planner's restated-projection pass rewrites `ORDER BY n.k` into).
fn order_matches_item(
    order_item: &OrderItem,
    proj: &Projection,
    var: &SmallName,
    key: &SmallName,
) -> bool {
    if let Some(k) = resolved_prop(&order_item.expr, var) {
        return k.0 == *key;
    }
    if let Expr::Variable(v) = &order_item.expr {
        let out_name = proj.output_name(0);
        return v.with_str(|s| s == out_name);
    }
    false
}

/// Lower `MATCH (n:L) [WHERE …] RETURN DISTINCT n.k [AS a] ORDER BY n.k|a [ASC|DESC] [SKIP s] [LIMIT l]`.
pub(super) fn compile_distinct_plan(
    shape: DistinctShape<'_>,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    let DistinctShape {
        node,
        label,
        entries,
        conjuncts,
        items,
        order,
        skip,
        limit,
        pattern_prop_params,
    } = shape;
    let node_var = node.variable.as_ref()?;
    let ([item], [order_item]) = (items, order) else {
        return None;
    };
    let key_token = resolved_prop(&item.expr, node_var)?;
    if !order_matches_item(order_item, item, node_var, &key_token.0) {
        return None;
    }
    let (skip_bound, limit_bound) = parse_page_bounds(skip, limit, true)?;
    let (columns, phys_items) = compile_node_projections(items, Some(node_var))?;
    let residual = CompiledResiduals::compile(node_var, &entries, &conjuncts, true)?;

    let label_box: Option<Box<str>> = label.map(Box::from);
    let fallback = PhysicalOp::Project {
        input: Box::new(PhysicalOp::TopK {
            input: Box::new(PhysicalOp::Distinct {
                input: Box::new(residual.apply(PhysicalOp::NodeScan {
                    label: label_box,
                    direction: Extremum::Min,
                    out_slot: 0,
                })),
                slot: 0,
                key: key_token.clone(),
            }),
            slot: 0,
            key: key_token.clone(),
            ascending: order_item.ascending,
            skip: skip_bound.clone(),
            limit: limit_bound.clone(),
        }),
        items: phys_items.clone(),
        slot_count: 1,
    };

    let key_text = key_token.0.to_string();
    let index_eligible = !node.force_scan
        && filters_only_read_prop(&entries, &conjuncts, node_var, &key_token.0)
        && label.is_some_and(|lbl| schema_has_range_index(schema, lbl, &key_text));

    let root = if let (true, Some(lbl)) = (index_eligible, label) {
        let direction = if order_item.ascending {
            Extremum::Min
        } else {
            Extremum::Max
        };
        let non_null = entries
            .iter()
            .any(|(k, v)| k.0 == key_token.0 && !matches!(v, Expr::Null))
            || conjuncts
                .iter()
                .any(|c| rejects_null_property(c, node_var, &key_token.0));

        let distinct_arm = residual.apply(PhysicalOp::DistinctKeyScan {
            label: lbl.into(),
            key: key_text.into_boxed_str(),
            direction,
            out_slot: 0,
            walk: 0,
            window: build_window(node_var, &key_token.0, &conjuncts),
        });
        let ordered_source = if non_null {
            distinct_arm
        } else {
            let null_arm = PhysicalOp::SlotLimit {
                input: Box::new(residual.apply(PhysicalOp::Filter {
                    input: Box::new(PhysicalOp::NodeScan {
                        label: Some(lbl.into()),
                        direction: Extremum::Min,
                        out_slot: 0,
                    }),
                    slot: 0,
                    predicate: NodeBytecode::from_null(key_token, true)?,
                })),
                limit: 1,
            };
            let arms = if order_item.ascending {
                [distinct_arm, null_arm]
            } else {
                [null_arm, distinct_arm]
            };
            PhysicalOp::Concat {
                arms: Box::new(arms),
            }
        };
        let preferred = project_and_page(ordered_source, phys_items, skip_bound, limit_bound);
        PhysicalOp::ChooseAccess {
            preferred: Box::new(preferred),
            fallback: Box::new(fallback),
        }
    } else if limit_bound.is_some() {
        fallback
    } else {
        return None;
    };

    let open_guard = OpenGuard::for_conjuncts(node_var, &conjuncts);
    Some(PhysicalPlan {
        columns: columns.into(),
        root,
        return_clause: 1,
        pattern_prop_params: pattern_prop_params.into_boxed_slice(),
        open_guard,
    })
}

/// Recognize `count(DISTINCT var.key)` (single ungrouped projection).
fn distinct_count_key(items: &[Projection], var: &SmallName) -> Option<NamedToken<PropKeyId>> {
    let [item] = items else {
        return None;
    };
    let Expr::Function {
        name,
        distinct: true,
        args,
    } = &item.expr
    else {
        return None;
    };
    if name.with_str(relate_ir::classify_aggregate) != Some(AggregateKind::Count) {
        return None;
    }
    let [arg] = args.as_slice() else {
        return None;
    };
    resolved_prop(arg, var)
}

/// Lower `MATCH (n:L) [WHERE <n.k predicates>] RETURN count(DISTINCT n.k)` to
/// `ChooseAccess { preferred: Aggregate([Count], DistinctKeyScan), fallback: Aggregate([CountDistinct], NodeScan) }`.
pub(super) fn compile_distinct_count_root(
    node: &NodePattern,
    label: Option<&str>,
    entries: &[(NamedToken<PropKeyId>, &Expr)],
    conjuncts: &[&Expr],
    items: &[Projection],
    schema: &SchemaSnapshot,
) -> Option<PhysicalOp> {
    let node_var = node.variable.as_ref()?;
    let key_token = distinct_count_key(items, node_var)?;
    let lbl = label?;
    let key_text = key_token.0.to_string();
    if !schema_has_range_index(schema, lbl, &key_text)
        || !filters_only_read_prop(entries, conjuncts, node_var, &key_token.0)
    {
        return None;
    }
    let residual = CompiledResiduals::compile(node_var, entries, conjuncts, true)?;
    let prop_expr = PhysicalExpr::NodeProp {
        slot: 0,
        key: key_token.clone(),
    };
    let fallback = PhysicalOp::Aggregate {
        input: Box::new(residual.apply(PhysicalOp::NodeScan {
            label: Some(lbl.into()),
            direction: Extremum::Min,
            out_slot: 0,
        })),
        aggs: Box::new([PhysicalAgg::CountDistinct(prop_expr.clone())]),
        slot_count: 1,
    };
    if node.force_scan {
        return Some(fallback);
    }
    let preferred = PhysicalOp::Aggregate {
        input: Box::new(residual.apply(PhysicalOp::DistinctKeyScan {
            label: lbl.into(),
            key: key_text.into_boxed_str(),
            direction: Extremum::Min,
            out_slot: 0,
            walk: 0,
            window: build_window(node_var, &key_token.0, conjuncts),
        })),
        aggs: Box::new([PhysicalAgg::Count(prop_expr)]),
        slot_count: 1,
    };
    Some(PhysicalOp::ChooseAccess {
        preferred: Box::new(preferred),
        fallback: Box::new(fallback),
    })
}
