//! The ordered index arm of the start-node candidate funnel (ADR-0853): a
//! range index's postings walked in key order, so an `ORDER BY n.p … LIMIT`
//! window can stop reading once it is full.

use relate_ir::{rejects_null_property, Expr, NodePattern, PathPattern};

use super::expr_safety::is_bare_node_scan_of;
use super::order_basis::OrderBasis;
use super::pattern_policies::RowFold;
use super::pushdown::flatten_and_owned;
use crate::graph::OrderedPostedWalk;
use crate::overlay::ExecGraph;
use crate::row::Row;

/// The walk that serves `np` in `basis` order, when every fact the arm needs
/// holds — and `None` for a clause that runs exactly as before:
///
/// - the basis is a property basis over `np`'s own variable, unbound in
///   `row`, and `np` is one static label with no inline map or `WHERE`;
/// - the view sees the committed base alone ([`ExecGraph::sees_exact_base_stats`]:
///   the range index's completeness is a statement about the latest
///   committed state, so a view with its own writes or a pinned older
///   snapshot scans);
/// - a RANGE index on `(label, key)` answers in `ORDER BY` order (complete
///   order map, both ends the same `Int` or `String` key variant);
/// - some conjunct of the clause's `WHERE` rejects a null `n.key`, so the
///   nodes the index never posts (no value) cannot have been answers.
pub(crate) fn ordered_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    basis: &OrderBasis,
) -> Option<OrderedPostedWalk> {
    let OrderBasis::Property {
        var,
        key,
        direction,
    } = basis
    else {
        return None;
    };
    let ([(label, _)], true, None, None) = (
        np.labels.as_slice(),
        np.labels_serve_by_name(),
        np.properties.as_ref(),
        np.where_clause.as_ref(),
    ) else {
        return None;
    };
    if np.variable.as_ref() != Some(var) || row.get_name(var).is_some() {
        return None;
    }
    if !conjuncts
        .iter()
        .any(|conjunct| rejects_null_property(conjunct, var, key))
    {
        return None;
    }
    if !graph.sees_exact_base_stats() {
        return None;
    }
    label.with_str(|label| {
        key.with_str(|key| {
            graph
                .base()
                .ordered_posted_walk_at(label, key, *direction, graph.snapshot_ts())
        })
    })
}

/// Whether the clause is one node scan over one input row that `fold`
/// consumes as a top-k window ordered by the scan's own order: the shape
/// whose answer is the first `keep` rows of that order — an id-ascending
/// scan, or a range index walked in key order that will serve it
/// ([`ordered_arm`] owns when). [`is_bare_node_scan_of`] owns what a scan
/// the walker may stop is.
pub(crate) fn is_ordered_node_scan(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    fold: &dyn RowFold,
) -> bool {
    let ([row], false, [path]) = (rows, optional, patterns) else {
        return false;
    };
    let (Some(node), Some(basis)) = (path.nodes.first(), fold.window_basis()) else {
        return false;
    };
    if !is_bare_node_scan_of(patterns, where_clause, basis.var()) {
        return false;
    }
    match basis {
        OrderBasis::Id(_) => true,
        OrderBasis::Property { .. } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            ordered_arm(graph, node, row, &conjuncts, &basis).is_some()
        }
    }
}
