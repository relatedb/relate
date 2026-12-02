//! 0-hop range-indexed count fast path dispatched from [`super::morsel_agg`]:
//! answers ungrouped pure-count projections (`count(*)` / `count(var)`) over a
//! single range comparison on a static label conjunction or disjunction by
//! streaming declared range postings through [`ExecGraph::count_range_arms`].

use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_ir::{Expr, LabelScanShape, PathPattern};

use crate::graph::RangeSeek;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{binding, leaf_seek, Binding, Seek};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use super::shortcut_common::{count_value, is_node_count, node_has_no_inline_predicates};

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
pub(super) fn try_fold_zero_hop_range_count(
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
    let Seek::Range(key, RangeSeek::Cmp { op, bound }) = &seek else {
        return Ok(None);
    };
    if !arms.iter().any(|arm| seek.servable(graph, arm, true)) {
        return Ok(None);
    }
    let Some(matched) = graph.count_range_arms(&arms, key, *op, bound)? else {
        return Ok(None);
    };
    #[cfg(test)]
    super::kernels::kernel_engaged();
    let val = count_value(matched as u64);
    let mut row = Row::new();
    for (idx, item) in output.items.iter().enumerate() {
        row.insert(item.output_name(idx), val.clone());
    }
    Ok(Some(finish_folded_rows(graph, output, vec![row])?))
}
