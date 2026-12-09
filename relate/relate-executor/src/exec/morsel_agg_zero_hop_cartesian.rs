//! 0-hop 2-node Cartesian pure-count fold dispatched from [`super::morsel_agg`].
//!
//! Answers `MATCH (a ...), (b ...) [WHERE <pred_a> AND <pred_b> [AND a <> b | a = b]] RETURN count(*)`
//! (and `count(a)` / `count(b)`) in `O(|A| + |B|)` — or `O(1)` when both sides
//! answer from MVCC-exact [`CountProbe`] statistics — using the set-cardinality
//! identities:
//! - no cross-predicate: `|A| * |B|`
//! - `a <> b`: `|A| * |B| - |A ∩ B|` (collapsing to `|A| * (|B| - 1)` when `B`
//!   is unfiltered all-nodes, since `A ⊆ B`)
//! - `a = b`: `|A ∩ B|`
//!
//! Supports arbitrary label expressions on either node (single label,
//! multi-label `:A:B`, disjunction `:A|B`, negation `:!A`, or unlabeled `(n)`),
//! inline properties, and `WHERE` predicates compiled via `NodeBytecode`
//! ([`PreparedNodeFilter`]) when compilable.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Error, NodeId, Result, Value};
use relate_ir::{BinaryOp, Expr, NodePattern, PathPattern};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::{expr_vars, predicate_holds};
use crate::graph::CountProbe;
use crate::hash_seed::IdSet;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{binding, node_candidate_stream, Binding};
use crate::row::Row;

use super::agg_fold::{FoldOutput, FoldedReturn};
use super::morsel_agg_zero_hop::finish_zero_hop_count;
use super::morsel_agg_zero_hop_grouped::{select_surviving_nodes, try_compile_zero_hop_target};
use super::morsel_pipeline::PreparedNodeFilter;
use super::parallel_budget;
use super::shortcut_common::{is_node_count, node_has_no_inline_predicates, node_population, Pop};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CrossRelation {
    None,
    Neq,
    Eq,
    Contradiction,
}

struct Side<'a> {
    np: &'a NodePattern,
    var: Option<&'a SmallName>,
    conjs: Vec<Expr>,
}

/// Try to fold a 2-pattern 0-hop Cartesian `MATCH (a ...), (b ...)` feeding
/// an ungrouped pure-count projection (`count(*)`, `count(a)`, `count(b)`).
pub(super) fn try_fold_zero_hop_cartesian_count(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: (&PathPattern, &PathPattern),
    conjuncts: &[Expr],
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    if super::kernels::kernels_stood_down(graph.base()) {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    let (p0, p1) = patterns;
    if p0.selector.is_some()
        || p1.selector.is_some()
        || p0.where_clause.is_some()
        || p1.where_clause.is_some()
    {
        return Ok(None);
    }
    let ([np0], true) = (&p0.nodes[..], p0.rels.is_empty()) else {
        return Ok(None);
    };
    let ([np1], true) = (&p1.nodes[..], p1.rels.is_empty()) else {
        return Ok(None);
    };

    let var0 = match binding(np0, entering) {
        Binding::Unbound(v) => Some(v),
        Binding::Anonymous => None,
        Binding::Bound(_) | Binding::Mismatch => return Ok(None),
    };
    let var1 = match binding(np1, entering) {
        Binding::Unbound(v) => Some(v),
        Binding::Anonymous => None,
        Binding::Bound(_) | Binding::Mismatch => return Ok(None),
    };
    if let (Some(v0), Some(v1)) = (var0, var1) {
        if v0 == v1 {
            return Ok(None);
        }
    }

    // Every projection item must be `count(*)`, `count(var0)`, or `count(var1)`.
    let item_ok = |expr: &Expr| {
        matches!(expr, Expr::CountStar)
            || var0.is_some_and(|v| is_node_count(expr, v))
            || var1.is_some_and(|v| is_node_count(expr, v))
    };
    if !output.items.iter().all(|item| item_ok(&item.expr)) {
        return Ok(None);
    }

    // Inline properties/predicates on either node must not reference the peer.
    if inline_references_var(np0, var1) || inline_references_var(np1, var0) {
        return Ok(None);
    }

    let mut conj0 = Vec::new();
    let mut conj1 = Vec::new();
    let mut has_eq = false;
    let mut has_neq = false;
    let mut outer_only = Vec::new();
    let mut vars = HashSet::new();

    for conj in conjuncts {
        vars.clear();
        expr_vars(conj, &mut vars);
        let touches0 = var0.is_some_and(|v| v.with_str(|s| vars.contains(s)));
        let touches1 = var1.is_some_and(|v| v.with_str(|s| vars.contains(s)));
        match (touches0, touches1) {
            (false, false) => outer_only.push(conj),
            (true, false) => conj0.push(conj.clone()),
            (false, true) => conj1.push(conj.clone()),
            (true, true) => match classify_node_identity_cmp(conj, var0, var1) {
                Some(BinaryOp::Neq) => has_neq = true,
                Some(BinaryOp::Eq) => has_eq = true,
                _ => return Ok(None),
            },
        }
    }

    for conj in outer_only {
        if !predicate_holds(graph, entering, conj, params)? {
            return finish_cartesian_count(graph, output, 0);
        }
    }

    let cross = match (has_eq, has_neq) {
        (false, false) => CrossRelation::None,
        (false, true) => CrossRelation::Neq,
        (true, false) => CrossRelation::Eq,
        (true, true) => CrossRelation::Contradiction,
    };
    if cross == CrossRelation::Contradiction {
        return finish_cartesian_count(graph, output, 0);
    }

    let side0 = Side {
        np: np0,
        var: var0,
        conjs: conj0,
    };
    let side1 = Side {
        np: np1,
        var: var1,
        conjs: conj1,
    };

    let ctx = ExecCtx::new(graph, params);
    let total = match cross {
        CrossRelation::Contradiction => 0,
        CrossRelation::None => {
            let count0 = count_side(ctx, &side0, entering)?;
            if count0 == 0 {
                0
            } else {
                let count1 = count_side(ctx, &side1, entering)?;
                checked_mul_u64(count0, count1)?
            }
        }
        CrossRelation::Neq | CrossRelation::Eq => {
            // Subset shortcut: if either side is unfiltered all-live-nodes,
            // `other ⊆ all` guarantees `|A ∩ B| == |other|`.
            if is_all_live_nodes(&side1) {
                let count0 = count_side(ctx, &side0, entering)?;
                if count0 == 0 {
                    0
                } else if cross == CrossRelation::Eq {
                    count0
                } else {
                    let count1 = count_side(ctx, &side1, entering)?;
                    checked_mul_sub_u64(count0, count1, count0)?
                }
            } else if is_all_live_nodes(&side0) {
                let count1 = count_side(ctx, &side1, entering)?;
                if count1 == 0 {
                    0
                } else if cross == CrossRelation::Eq {
                    count1
                } else {
                    let count0 = count_side(ctx, &side0, entering)?;
                    checked_mul_sub_u64(count0, count1, count1)?
                }
            } else {
                count_with_intersection(ctx, &side0, &side1, entering, cross)?
            }
        }
    };

    finish_cartesian_count(graph, output, total)
}

fn finish_cartesian_count(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    total: u64,
) -> Result<Option<FoldedReturn>> {
    #[cfg(test)]
    super::kernels::kernel_engaged();
    Ok(Some(finish_zero_hop_count(graph, output, total)?))
}

fn inline_references_var(np: &NodePattern, peer: Option<&SmallName>) -> bool {
    let Some(peer) = peer else {
        return false;
    };
    let mut vars = HashSet::new();
    if let Some(props) = &np.properties {
        expr_vars(props, &mut vars);
    }
    if let Some(inline_where) = &np.where_clause {
        expr_vars(inline_where, &mut vars);
    }
    peer.with_str(|s| vars.contains(s))
}

fn classify_node_identity_cmp(
    expr: &Expr,
    var0: Option<&SmallName>,
    var1: Option<&SmallName>,
) -> Option<BinaryOp> {
    let (Some(v0), Some(v1)) = (var0, var1) else {
        return None;
    };
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    if !matches!(op, BinaryOp::Eq | BinaryOp::Neq) {
        return None;
    }
    let (Expr::Variable(l), Expr::Variable(r)) = (left.as_ref(), right.as_ref()) else {
        return None;
    };
    if (l == v0 && r == v1) || (l == v1 && r == v0) {
        Some(*op)
    } else {
        None
    }
}

fn is_all_live_nodes(side: &Side<'_>) -> bool {
    side.conjs.is_empty()
        && !side.np.force_scan
        && node_has_no_inline_predicates(side.np)
        && matches!(node_population(side.np), Pop::Any)
}

fn exact_unfiltered_count(graph: &ExecGraph<'_>, side: &Side<'_>) -> Option<u64> {
    if !side.conjs.is_empty() || side.np.force_scan || !node_has_no_inline_predicates(side.np) {
        return None;
    }
    let probe = match node_population(side.np) {
        Pop::Any => CountProbe::AllNodes,
        Pop::Label(label) => CountProbe::Label(label.to_string()),
        Pop::No => return None,
    };
    graph
        .base()
        .windowed_stats_count(|| graph.sees_exact_base_stats(), probe)
}

fn for_each_side_batch(
    ctx: ExecCtx<'_>,
    side: &Side<'_>,
    entering: &Row,
    mut on_batch: impl FnMut(&[NodeId]) -> Result<()>,
) -> Result<()> {
    let stream = node_candidate_stream(ctx.graph, side.np, entering, ctx.params, &side.conjs)?;
    if stream.is_empty() {
        return Ok(());
    }
    let compiled_target = try_compile_zero_hop_target(side.np, &side.conjs, side.var, entering);
    let mut compiled_filter = match compiled_target.as_ref() {
        Some(target) => Some(PreparedNodeFilter::prepare(ctx, target)?),
        None => None,
    };
    let var_name = side.var.map(|v| v.to_string());
    let mut surviving = Vec::with_capacity(BATCH_ROWS);
    let mut scratch_row = entering.clone();
    stream.for_each_batch(ctx.graph, BATCH_ROWS, |batch| {
        let count = select_surviving_nodes(
            ctx,
            batch,
            side.np,
            var_name.as_deref(),
            entering,
            &side.conjs,
            &mut compiled_filter,
            &mut surviving,
            &mut scratch_row,
        )?;
        if count > 0 {
            on_batch(&surviving)?;
        }
        Ok(ControlFlow::Continue(()))
    })
}

fn count_side(ctx: ExecCtx<'_>, side: &Side<'_>, entering: &Row) -> Result<u64> {
    if let Some(exact) = exact_unfiltered_count(ctx.graph, side) {
        return Ok(exact);
    }
    let mut total = 0u64;
    for_each_side_batch(ctx, side, entering, |surviving| {
        total = total
            .checked_add(surviving.len() as u64)
            .ok_or_else(|| Error::execution("count overflow"))?;
        Ok(())
    })?;
    Ok(total)
}

fn count_with_intersection(
    ctx: ExecCtx<'_>,
    side0: &Side<'_>,
    side1: &Side<'_>,
    entering: &Row,
    cross: CrossRelation,
) -> Result<u64> {
    let est0 = parallel_budget::seed_node_count(ctx.graph.base(), side0.np);
    let est1 = parallel_budget::seed_node_count(ctx.graph.base(), side1.np);
    let (build, probe) = if est0 <= est1 {
        (side0, side1)
    } else {
        (side1, side0)
    };

    let mut build_set: IdSet<NodeId> = IdSet::default();
    let mut retained = ctx.graph.retain_bytes(0)?;
    let mut charge = WorkspaceCharge::retain_with(|| retained.total())?;
    let entry_bytes = std::mem::size_of::<NodeId>() as u64;

    for_each_side_batch(ctx, build, entering, |surviving| {
        let mut added = 0u64;
        for &id in surviving {
            if build_set.insert(id) {
                added += 1;
            }
        }
        if added > 0 {
            retained.add_bytes(ctx.graph, added.saturating_mul(entry_bytes))?;
            super::morsel_agg::sync_group_charge(&retained, &mut charge)?;
        }
        Ok(())
    })?;

    let build_count = build_set.len() as u64;
    if build_count == 0 {
        return Ok(0);
    }

    let mut probe_count = 0u64;
    let mut overlap = 0u64;
    for_each_side_batch(ctx, probe, entering, |surviving| {
        probe_count = probe_count
            .checked_add(surviving.len() as u64)
            .ok_or_else(|| Error::execution("count overflow"))?;
        for &id in surviving {
            if build_set.contains(&id) {
                overlap += 1;
            }
        }
        Ok(())
    })?;

    match cross {
        CrossRelation::Eq => Ok(overlap),
        CrossRelation::Neq => checked_mul_sub_u64(build_count, probe_count, overlap),
        CrossRelation::None | CrossRelation::Contradiction => {
            unreachable!("intersection helper only called for Eq or Neq")
        }
    }
}

fn checked_mul_u64(a: u64, b: u64) -> Result<u64> {
    let prod = (a as u128) * (b as u128);
    if prod > i64::MAX as u128 {
        return Err(Error::execution("count overflow"));
    }
    Ok(prod as u64)
}

fn checked_mul_sub_u64(a: u64, b: u64, sub: u64) -> Result<u64> {
    let prod = (a as u128) * (b as u128);
    let diff = prod
        .checked_sub(sub as u128)
        .ok_or_else(|| Error::execution("count overflow"))?;
    if diff > i64::MAX as u128 {
        return Err(Error::execution("count overflow"));
    }
    Ok(diff as u64)
}
