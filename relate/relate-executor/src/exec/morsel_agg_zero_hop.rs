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

use super::agg_fold::{finish_folded_rows, project_ranked_row, FoldOutput, FoldedReturn, Rank};
use super::shortcut_common::{is_node_count, node_has_no_inline_predicates};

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
    if output.items.is_empty()
        || !output
            .items
            .iter()
            .all(|item| is_node_count(&item.expr, var))
    {
        return Ok(None);
    }
    let [conjunct] = conjuncts else {
        return Ok(None);
    };
    let Some(Seek::Range(key, RangeSeek::Cmp { op, bound })) =
        leaf_seek(var, conjunct, graph, entering, params)
    else {
        return Ok(None);
    };
    let Some(matched) = graph.count_range_arms(&arms, &key, op, &bound)? else {
        return Ok(None);
    };
    let Ok(count) = i64::try_from(matched) else {
        return Ok(None);
    };
    #[cfg(test)]
    super::kernels::kernel_engaged();
    let ranks: Vec<Rank> = (0..output.items.len()).map(Rank::Agg).collect();
    let row = project_ranked_row(output.items, &ranks, &[], |_| Value::Int(count));
    Ok(Some(finish_folded_rows(graph, output, vec![row])?))
}
