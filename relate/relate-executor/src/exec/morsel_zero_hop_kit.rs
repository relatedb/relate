//! Shared 0-hop candidate-scan kit used by the 0-hop aggregate folds
//! (`morsel_agg_zero_hop`, `morsel_agg_zero_hop_grouped`, and
//! `morsel_agg_zero_hop_cartesian`).

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, Result};
use relate_ir::{Expr, NodePattern};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::{expr_vars, where_clause_holds};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{bind_node_stub, binding, Binding};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use super::candidates::node_ok;
use super::kernels::program::{compile_node_in_scope, NodeTarget};
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel::BatchSource;
use super::pushdown::conjuncts_hold;
use super::shortcut_common::count_value;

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

/// Emit a single-row 0-hop count projection and record kernel engagement in
/// test builds.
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

/// Immutable description of a 0-hop node scan plus its optional compiled
/// [`NodeTarget`]. Built once per fold and shared across parallel workers so
/// callers never re-thread the scan inputs or re-compile the target.
pub(super) struct ZeroHopScan<'a> {
    np: &'a NodePattern,
    var_name: Option<String>,
    entering: &'a Row,
    conjuncts: &'a [Expr],
    compiled_target: Option<NodeTarget<'a>>,
}

impl<'a> ZeroHopScan<'a> {
    /// Bundle a 0-hop node pattern, its optional unbound variable, entering
    /// row, and single-node `WHERE` conjuncts, compiling a `NodeTarget` for
    /// `NodeBytecode` batch filtering (ADR-0720) when eligible.
    pub(super) fn compile(
        np: &'a NodePattern,
        var: Option<&SmallName>,
        entering: &'a Row,
        conjuncts: &'a [Expr],
    ) -> Self {
        let compiled_target = try_compile_zero_hop_target(np, conjuncts, var, entering);
        Self {
            np,
            var_name: var.map(|v| v.to_string()),
            entering,
            conjuncts,
            compiled_target,
        }
    }

    pub(super) fn var_name(&self) -> Option<&str> {
        self.var_name.as_deref()
    }

    /// Prepare a per-worker [`ZeroHopFilter`] against `ctx`.
    pub(super) fn prepare(&self, ctx: ExecCtx<'_>) -> Result<ZeroHopFilter<'_>> {
        match self.compiled_target.as_ref() {
            Some(target) => Ok(ZeroHopFilter::Compiled(PreparedNodeFilter::prepare(
                ctx, target,
            )?)),
            None => Ok(ZeroHopFilter::Predicates {
                scan: self,
                local_row: self.entering.clone(),
            }),
        }
    }

    /// Stream every non-empty surviving batch from `source` through this scan's
    /// prepared filter into `on_batch`.
    pub(super) fn for_each_surviving_batch(
        &self,
        ctx: ExecCtx<'_>,
        source: BatchSource<'_>,
        mut on_batch: impl FnMut(&[NodeId]) -> Result<()>,
    ) -> Result<()> {
        let mut filter = self.prepare(ctx)?;
        let mut surviving = Vec::with_capacity(BATCH_ROWS);
        source.for_each_batch(ctx.graph, |batch| {
            let count = filter.select_into(ctx, batch, &mut surviving)?;
            if count > 0 {
                on_batch(&surviving)?;
            }
            Ok(())
        })
    }
}

/// Prepared 0-hop candidate-batch filter: either a compiled `NodeBytecode`
/// filter or the general per-node `node_ok` + canonical `WHERE` fallback.
pub(super) enum ZeroHopFilter<'a> {
    Compiled(PreparedNodeFilter<'a>),
    Predicates {
        scan: &'a ZeroHopScan<'a>,
        local_row: Row,
    },
}

impl ZeroHopFilter<'_> {
    /// Invoke `on_survive` for every node in `batch` admitted by this filter.
    pub(super) fn for_each_survivor(
        &mut self,
        ctx: ExecCtx<'_>,
        batch: &[NodeId],
        mut on_survive: impl FnMut(NodeId),
    ) -> Result<()> {
        match self {
            Self::Compiled(filter) => filter.for_each_survivor(ctx, batch, on_survive),
            Self::Predicates { scan, local_row } => {
                let graph = ctx.graph;
                let params = ctx.params;
                for &id in batch {
                    graph.cancel_tick()?;
                    if !node_ok(graph, id, scan.np, scan.entering, params)? {
                        continue;
                    }
                    if let Some(name) = scan.var_name.as_deref() {
                        local_row.insert(name.to_owned(), bind_node_stub(graph, id));
                    }
                    let ok = where_clause_holds(
                        graph,
                        local_row,
                        scan.np.where_clause.as_ref(),
                        params,
                    )? && conjuncts_hold(graph, local_row, scan.conjuncts, params)?;
                    if ok {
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

fn try_compile_zero_hop_target<'a>(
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
        // Load-bearing inside the loop: anonymous patterns with no conjuncts
        // (`MATCH (:A)`) still compile a label-only target, whereas an
        // anonymous pattern with a WHERE conjunct declines.
        let v = var?;
        if vars.len() != 1 || !v.with_str(|vs| vars.iter().all(|name| name == vs)) {
            return None;
        }
        grouped.entry(v.clone()).or_default().push(conj);
    }
    compile_node_in_scope(np, &grouped, crate::eval::ValueScope::none())
}
