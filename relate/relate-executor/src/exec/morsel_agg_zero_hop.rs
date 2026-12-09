//! 0-hop aggregate fast paths dispatched from [`super::morsel_agg`]:
//! 1. Range-indexed count (`try_fold_zero_hop_range_count`): answers ungrouped
//!    pure-count projections (`count(*)` / `count(var)`) over a single range
//!    comparison on a static label conjunction or disjunction by streaming
//!    declared range postings through [`ExecGraph::count_range_arms`].
//! 2. Parallel filtered node-scan count (`try_fold_zero_hop_parallel_count`):
//!    answers ungrouped pure-count projections (`count(*)` / `count(var)`) over
//!    a 0-hop `MATCH (n:Label) WHERE <pred>` by partitioning [`CandidateStream`]
//!    morsels across read-only MVCC workers via [`super::parallel::run_stream_parallel`].
//! 3. Parallel grouped / multi-aggregate (`try_fold_zero_hop_parallel_grouped`):
//!    answers 0-hop grouped and non-count ungrouped aggregates over read-only
//!    MVCC snapshots with `NodeBytecode` batching and coordinator merge.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;

use relate_core::tokens::CHARGE_QUANTUM_BYTES;
use relate_core::{Error, NodeId, Result, Value};
use relate_ir::{Expr, LabelScanShape, NodePattern, PathPattern};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::{expr_vars, predicate_holds};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{bind_node_stub, binding, leaf_seek, node_candidate_stream, Binding};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use super::candidates::node_ok;
use super::kernels::program::{compile_node_in_scope, NodeTarget};
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;
use super::shortcut_common::{count_value, is_node_count, node_has_no_inline_predicates};

/// Resolve a 0-hop node pattern's unbound variable name against `entering`:
/// `Some(Some(var))` for an unbound named node, `Some(None)` for an anonymous
/// node, and `None` when the variable is already bound or mismatched.
pub(super) fn optional_pattern_binding<'a>(
    np: &'a NodePattern,
    entering: &Row,
) -> Option<Option<&'a SmallName>> {
    match binding(np, entering) {
        Binding::Unbound(var) => Some(Some(var)),
        Binding::Anonymous => Some(None),
        Binding::Bound(_) | Binding::Mismatch => None,
    }
}

/// Compile a 0-hop node pattern and its single-node `WHERE` conjuncts into a
/// `NodeTarget` for `NodeBytecode` batch filtering (ADR-0720).
pub(super) fn try_compile_zero_hop_target<'a>(
    np: &'a NodePattern,
    conjuncts: &'a [Expr],
    var: Option<&SmallName>,
    entering: &Row,
) -> Option<NodeTarget<'a>> {
    if !entering.is_empty() {
        return None;
    }
    let mut grouped: BTreeMap<SmallName, Vec<&Expr>> = BTreeMap::new();
    let mut vars = HashSet::new();
    for conj in conjuncts {
        vars.clear();
        expr_vars(conj, &mut vars);
        let v = var?;
        if vars.len() != 1 || !v.with_str(|vs| vars.iter().all(|name| name == vs)) {
            return None;
        }
        grouped.entry(v.clone()).or_default().push(conj);
    }
    compile_node_in_scope(np, &grouped, crate::eval::ValueScope::none())
}

/// Prepared 0-hop candidate-batch filter: either a compiled `NodeBytecode`
/// filter or the general per-node `node_ok` + `predicate_holds` fallback.
pub(super) enum ZeroHopFilter<'a> {
    Compiled(PreparedNodeFilter<'a>),
    Predicates {
        np: &'a NodePattern,
        var_name: Option<&'a str>,
        entering: &'a Row,
        conjuncts: &'a [Expr],
    },
}

impl<'a> ZeroHopFilter<'a> {
    /// Prepare a batch filter from an optional compiled target, falling back
    /// to per-node predicate evaluation when compilation declined.
    pub(super) fn prepare(
        ctx: ExecCtx<'_>,
        compiled_target: Option<&'a NodeTarget<'a>>,
        np: &'a NodePattern,
        var_name: Option<&'a str>,
        entering: &'a Row,
        conjuncts: &'a [Expr],
    ) -> Result<Self> {
        match compiled_target {
            Some(target) => Ok(Self::Compiled(PreparedNodeFilter::prepare(ctx, target)?)),
            None => Ok(Self::Predicates {
                np,
                var_name,
                entering,
                conjuncts,
            }),
        }
    }

    /// Invoke `on_survive` for every node in `batch` admitted by this filter.
    pub(super) fn for_each_survivor(
        &mut self,
        ctx: ExecCtx<'_>,
        batch: &[NodeId],
        mut on_survive: impl FnMut(NodeId),
    ) -> Result<()> {
        match self {
            Self::Compiled(filter) => filter.for_each_survivor(ctx, batch, on_survive),
            Self::Predicates {
                np,
                var_name,
                entering,
                conjuncts,
            } => {
                let graph = ctx.graph;
                let params = ctx.params;
                let mut local_row = (*entering).clone();
                for &id in batch {
                    graph.cancel_tick()?;
                    if !node_ok(graph, id, np, entering, params)? {
                        continue;
                    }
                    if let Some(name) = *var_name {
                        local_row.insert(name.to_owned(), bind_node_stub(graph, id));
                    }
                    if let Some(inline_where) = &np.where_clause {
                        if !predicate_holds(graph, &local_row, inline_where, params)? {
                            continue;
                        }
                    }
                    let mut holds = true;
                    for conj in *conjuncts {
                        if !predicate_holds(graph, &local_row, conj, params)? {
                            holds = false;
                            break;
                        }
                    }
                    if holds {
                        on_survive(id);
                    }
                }
                Ok(())
            }
        }
    }

    /// Collect surviving `NodeId`s for `batch` into `surviving` and return the
    /// survivor count.
    pub(super) fn select_into(
        &mut self,
        ctx: ExecCtx<'_>,
        batch: &[NodeId],
        surviving: &mut Vec<NodeId>,
    ) -> Result<usize> {
        surviving.clear();
        self.for_each_survivor(ctx, batch, |id| surviving.push(id))?;
        Ok(surviving.len())
    }
}

/// Try to fold a 0-hop aggregate `MATCH`: range-indexed count first, then
/// parallel ungrouped pure-count, then parallel grouped / multi-aggregate.
pub(super) fn try_fold_zero_hop(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    path: &PathPattern,
    conjuncts: &[Expr],
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    if let Some(folded) =
        try_fold_zero_hop_range_count(graph, rows, path, conjuncts, output, params)?
    {
        return Ok(Some(folded));
    }
    if let Some(folded) =
        try_fold_zero_hop_parallel_count(graph, rows, path, conjuncts, output, params)?
    {
        return Ok(Some(folded));
    }
    super::morsel_agg_zero_hop_grouped::try_fold_zero_hop_parallel_grouped(
        graph, rows, path, conjuncts, output, params,
    )
}

pub(super) fn finish_zero_hop_count(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    count: u64,
) -> Result<FoldedReturn> {
    #[cfg(test)]
    super::kernels::kernel_engaged();
    let val = count_value(count);
    let mut row = Row::new();
    for (idx, item) in output.items.iter().enumerate() {
        row.insert(item.output_name(idx), val.clone());
    }
    finish_folded_rows(graph, output, vec![row])
}

/// Try to fold a 0-hop ungrouped pure-count `MATCH` (`count(*)` / `count(var)`)
/// over a single range comparison on a static label conjunction or disjunction.
///
/// Declines (`Ok(None)`) when:
/// - kernels are stood down for the graph,
/// - `rows` is not a single driving row,
/// - `path` needs GPM, is not a single relationship-free node, or carries
///   `force_scan` / inline node predicates,
/// - the node variable is already row-bound or its label expression is not a
///   static conjunction/disjunction,
/// - any projection item is not `count(*)` / `count(var)`,
/// - `conjuncts` is not a single range comparison seek,
/// - every arm exceeds ADR-0493's crossover threshold (`!Seek::servable`), or
/// - `ExecGraph::count_range_arms` declines (active write overlay or missing
///   range index).
fn try_fold_zero_hop_range_count(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    path: &PathPattern,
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
    if path.needs_gpm() {
        return Ok(None);
    }
    let ([np], true) = (&path.nodes[..], path.rels.is_empty()) else {
        return Ok(None);
    };
    if np.force_scan || !node_has_no_inline_predicates(np) {
        return Ok(None);
    }
    let Binding::Unbound(var) = binding(np, entering) else {
        return Ok(None);
    };
    let arms: Vec<Vec<String>> = match np.label_scan() {
        LabelScanShape::Disjunction(arms) => arms
            .arms()
            .map(|arm| arm.map(|label| label.to_string()).collect())
            .collect(),
        LabelScanShape::Conjunction => {
            vec![np.label_names().map(|label| label.to_string()).collect()]
        }
        LabelScanShape::All => return Ok(None),
    };
    if !output
        .items
        .iter()
        .all(|item| is_node_count(&item.expr, var))
    {
        return Ok(None);
    }
    let [conjunct] = conjuncts else {
        return Ok(None);
    };
    let Some(seek) = leaf_seek(var, conjunct, graph, entering, params) else {
        return Ok(None);
    };
    let Some(matched) = seek.count_range_arms(graph, &arms)? else {
        return Ok(None);
    };
    Ok(Some(finish_zero_hop_count(graph, output, matched as u64)?))
}

/// Concrete batch source for [`fold_batches_count`]: either a parallel worker's
/// [`parallel::MorselSource`] or a serial [`crate::pattern_walk::CandidateStream`].
enum BatchSource<'a> {
    Parallel(&'a parallel::MorselSource<'a>),
    Serial(&'a crate::pattern_walk::CandidateStream),
}

impl BatchSource<'_> {
    fn for_each_batch(
        &self,
        graph: &ExecGraph<'_>,
        mut on_batch: impl FnMut(&[NodeId]) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Parallel(source) => source.for_each_batch(graph, |b| {
                on_batch(b)?;
                Ok(ControlFlow::Continue(()))
            }),
            Self::Serial(stream) => stream.for_each_batch(graph, BATCH_ROWS, |b| {
                on_batch(b)?;
                Ok(ControlFlow::Continue(()))
            }),
        }
    }
}

/// Fold every batch from `source` through `filter` into a surviving-node tally.
fn fold_batches_count(
    ctx: ExecCtx<'_>,
    filter: &mut ZeroHopFilter<'_>,
    source: BatchSource<'_>,
) -> Result<u64> {
    let mut tally = 0u64;
    source.for_each_batch(ctx.graph, |batch| {
        let mut count = 0u64;
        filter.for_each_survivor(ctx, batch, |_| count += 1)?;
        tally = tally
            .checked_add(count)
            .ok_or_else(|| Error::execution("count overflow"))?;
        Ok(())
    })?;
    Ok(tally)
}

/// Parallelize 0-hop filtered node-scan `count(*)` / `count(var)` over a
/// read-only MVCC snapshot via [`parallel::run_stream_parallel`].
///
/// Handles arbitrary read-only `WHERE` predicates — including `EXISTS { ... }`,
/// `NOT EXISTS { ... }`, `COUNT { ... }`, and inline node predicates — with
/// zero intermediate row materialization and strict per-worker `TokenLedger`
/// accounting (`with_worker_ledger`).
fn try_fold_zero_hop_parallel_count(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    path: &PathPattern,
    conjuncts: &[Expr],
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    if !parallel::can_run_parallel(graph) {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    if path.selector.is_some() || path.where_clause.is_some() {
        return Ok(None);
    }
    let ([np], true) = (&path.nodes[..], path.rels.is_empty()) else {
        return Ok(None);
    };
    let (var_opt, var_name): (Option<&relate_names::SmallName>, Option<String>) =
        match binding(np, entering) {
            Binding::Unbound(var) => {
                if !output
                    .items
                    .iter()
                    .all(|item| is_node_count(&item.expr, var))
                {
                    return Ok(None);
                }
                (Some(var), Some(var.to_string()))
            }
            Binding::Anonymous => {
                if !output
                    .items
                    .iter()
                    .all(|item| matches!(item.expr, Expr::CountStar))
                {
                    return Ok(None);
                }
                (None, None)
            }
            Binding::Bound(_) | Binding::Mismatch => return Ok(None),
        };

    let exec_ctx = ExecCtx::new(graph, params);
    // Defer var-length correlated `[NOT] EXISTS { (s)-[:R*]->(:T) }` to 64-lane
    // MS-BFS batch evaluation, which avoids per-seed traversals.
    if super::frontier::ms_bfs::has_batch_exists_conjunct(exec_ctx, conjuncts, var_opt) {
        return Ok(None);
    }

    let has_subquery = conjuncts.iter().any(|e| e.any(&mut Expr::reads_graph))
        || np
            .where_clause
            .as_ref()
            .is_some_and(|e| e.any(&mut Expr::reads_graph));
    let configured = relate_core::resolve_query_threads();
    let est_nodes =
        usize::try_from(parallel_budget::seed_node_count(graph.base(), np)).unwrap_or(usize::MAX);
    if parallel_budget::zero_hop_filter_budget(est_nodes, has_subquery)
        .decide(est_nodes, configured)
        .is_none()
    {
        return Ok(None);
    }

    let stream = node_candidate_stream(graph, np, entering, params, conjuncts)?;
    if stream.is_empty() {
        return Ok(Some(finish_zero_hop_count(graph, output, 0)?));
    }

    let n_starts = parallel_budget::stream_estimated_len(&stream, graph);
    let budget = parallel_budget::zero_hop_filter_budget(n_starts, has_subquery);

    let compiled_target = try_compile_zero_hop_target(np, conjuncts, var_opt, entering);
    let total = if let Some(parallel_total) = parallel::run_stream_parallel(
        exec_ctx,
        &stream,
        budget,
        CHARGE_QUANTUM_BYTES,
        0u64,
        |worker_ctx, source| {
            let mut filter = ZeroHopFilter::prepare(
                worker_ctx,
                compiled_target.as_ref(),
                np,
                var_name.as_deref(),
                entering,
                conjuncts,
            )?;
            fold_batches_count(worker_ctx, &mut filter, BatchSource::Parallel(source))
        },
        |acc, part| {
            *acc = acc
                .checked_add(part)
                .ok_or_else(|| Error::execution("count overflow"))?;
            Ok(())
        },
    )? {
        parallel_total
    } else {
        let mut filter = ZeroHopFilter::prepare(
            exec_ctx,
            compiled_target.as_ref(),
            np,
            var_name.as_deref(),
            entering,
            conjuncts,
        )?;
        fold_batches_count(exec_ctx, &mut filter, BatchSource::Serial(&stream))?
    };

    Ok(Some(finish_zero_hop_count(graph, output, total)?))
}
