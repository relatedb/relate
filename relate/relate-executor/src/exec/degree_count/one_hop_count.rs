//! `O(1)` CSR degree fast path for single-hop bound-anchor `COUNT { ... }`
//! subqueries (ADR-0739).

use relate_core::{Result, Value};
use relate_ir::{Direction, NodePattern, Query, RelPattern};

use crate::exec::shortcut_common::match_row_preserving_return_pattern;
use crate::exec::subquery_eval::SubqueryImports;
use crate::overlay::ExecGraph;

use super::{bare_target, ProvenHop};

/// Admitted single-hop bound-anchor shape for a `COUNT { ... }` subquery:
/// the bound anchor's resolved outer value, the traversed relationship
/// pattern and direction from the anchor, and the opposite target endpoint
/// pattern.
struct OneHopDegreeShape<'a> {
    anchor_val: &'a Value,
    rel: &'a RelPattern,
    dir: Direction,
    target: &'a NodePattern,
}

/// Admit a single-hop bound-anchor `COUNT` body and resolve its anchor binding
/// once from `imports`.
fn admit_one_hop_degree<'a>(
    query: &'a Query,
    imports: &'a SubqueryImports,
) -> Option<OneHopDegreeShape<'a>> {
    if !query.is_single_flat_part() {
        return None;
    }
    let path = match_row_preserving_return_pattern(&query.parts[0].clauses)?;
    if path.is_shortest_path_function || path.nodes.len() != 2 || path.rels.len() != 1 {
        return None;
    }
    if path.path_names().any(|var| imports.get(var).is_some()) {
        return None;
    }
    let rel = &path.rels[0];
    if rel
        .variable
        .as_ref()
        .is_some_and(|var| imports.get(var).is_some())
    {
        return None;
    }

    let left = &path.nodes[0];
    let right = &path.nodes[1];
    let left_val = left.variable.as_ref().and_then(|var| imports.get(var));
    let right_val = right.variable.as_ref().and_then(|var| imports.get(var));
    let (anchor, anchor_val, target, dir) = match (left_val, right_val) {
        (Some(val), None) => (left, val, right, rel.direction),
        (None, Some(val)) => (right, val, left, rel.direction.flip()),
        _ => return None,
    };
    if !anchor.is_unconstrained() {
        return None;
    }
    Some(OneHopDegreeShape {
        anchor_val,
        rel,
        dir,
        target,
    })
}

/// Prove adjacency exactness and endpoint-label homogeneity for `shape` and
/// read the bound anchor's degree in `O(1)`.
fn eval_one_hop_degree(
    graph: &ExecGraph<'_>,
    shape: OneHopDegreeShape<'_>,
) -> Result<Option<Value>> {
    let target = bare_target(shape.target);
    let Some(proof) = ProvenHop::prove_on_graph(graph, shape.rel, shape.dir, &target) else {
        return Ok(None);
    };
    graph.cancel_tick()?;
    let anchor_id = match shape.anchor_val {
        Value::Null => return Ok(Some(Value::Int(0))),
        Value::Node(node) => node.id,
        _ => return Ok(None),
    };
    let degree = graph.typed_adj_len_resolved(anchor_id, shape.dir, &proof.types);
    if !proof.is_still_valid(graph) {
        return Ok(None);
    }
    Ok(Some(Value::Int(degree as i64)))
}

/// `O(1)` CSR degree fast path for a single-hop bound-anchor `COUNT { ... }`
/// subquery (e.g. `COUNT { MATCH (n)-[r:E]->() }` or `COUNT { (n)-[:E]->(:N) }`,
/// including the form produced by `optional_degree_count` for `OPTIONAL MATCH`
/// degree histograms).
///
/// Reuses [`ProvenHop`] (ADR-0739) to prove clean adjacency, self-loop safety
/// for undirected hops, and target endpoint-label homogeneity, then reads
/// `typed_adj_len_resolved` without constructing a nested body or walking the
/// relationship list. Returns `Ok(None)` whenever any precondition or
/// concurrency check declines, falling through to the general evaluator.
pub(crate) fn try_eval_one_hop_degree(
    graph: &ExecGraph<'_>,
    imports: &SubqueryImports,
    query: &Query,
) -> Result<Option<Value>> {
    let Some(shape) = admit_one_hop_degree(query, imports) else {
        return Ok(None);
    };
    eval_one_hop_degree(graph, shape)
}
