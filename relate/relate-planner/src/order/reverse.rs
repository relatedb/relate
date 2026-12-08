use std::collections::HashSet;

use relate_ir::{NodePattern, PathPattern, PatternElement, QuantifiedPathPattern, RelPattern};

use super::{seed_on_rel_start, Bound, Hop};

/// Whether a quantified group's inner element sequence can be reversed
/// without changing semantics: no subpath variable, no group-level `WHERE`,
/// alternating `[Node, Rel, Node, ...]` with no named interior variables
/// (group variables bind lists in written left-to-right path order, so a
/// named interior node or relationship locks orientation). Covers every
/// unnamed var-length (`-[:R*m..n]->`) and postfixed quantifier
/// (`-[:R]->{m,n}`) as well as unnamed parenthesized groups.
fn is_reversible_quantified(qpp: &QuantifiedPathPattern) -> bool {
    qpp.implicit_var_length_rel()
        .is_some_and(|r| r.variable.is_none() && r.properties.is_none() && r.where_clause.is_none())
}

/// Whether `path` is an `elements`-backed chain containing at least one
/// reversible quantified step (no path-level GPM features such as selectors,
/// path modes, or path-level `WHERE`).
pub(super) fn has_reversible_quantified_elements(path: &PathPattern) -> bool {
    if path.mode.is_some() || path.selector.is_some() || path.where_clause.is_some() {
        return false;
    }
    if path.elements.len() < 3 || path.elements.len().is_multiple_of(2) {
        return false;
    }
    let mut saw_quantified = false;
    for (i, el) in path.elements.iter().enumerate() {
        match (i % 2, el) {
            (0, PatternElement::Node(_)) => {}
            (1, PatternElement::Relationship(r)) => {
                if r.var_length && r.variable.is_some() {
                    return false;
                }
            }
            (1, PatternElement::Quantified(qpp)) => {
                if !is_reversible_quantified(qpp) {
                    return false;
                }
                saw_quantified = true;
            }
            _ => return false,
        }
    }
    saw_quantified
}

/// The first and last node patterns of `path`, reading the compact `nodes`
/// view when populated and falling back to `boundary_nodes()` for
/// `elements`-only (quantified) patterns.
pub(super) fn path_endpoints(path: &PathPattern) -> Option<(&NodePattern, &NodePattern)> {
    if !path.nodes.is_empty() {
        path.nodes.first().zip(path.nodes.last())
    } else {
        path.boundary_nodes()
    }
}

/// Named paths, named variable-length relationships, path-level GPM
/// features (selectors, path modes, path-level `WHERE`), and quantified
/// groups with named interior variables stay in written order (TCK Match9).
/// Fixed-length patterns (including inline `WHERE`) and unnamed quantified
/// / var-length chains are eligible for reversal (`reversal_safe` guards
/// cross-variable inline predicates, and `reverse_path` flips both views).
fn orientation_locked(path: &PathPattern) -> bool {
    if path.has_path_name() || relate_ir::path_defers_qpp_predicates(path) {
        return true;
    }
    let compact_reversible = path.has_compact_alternating_elements()
        && path.nodes.len() >= 2
        && !path
            .rels
            .iter()
            .any(|rel| rel.var_length && rel.variable.is_some());
    !(compact_reversible || has_reversible_quantified_elements(path))
}

/// True when `path` may be reversed without changing query semantics or
/// element-predicate evaluation order under `bound`.
pub fn can_reverse_path(path: &PathPattern, bound: Bound<'_>) -> bool {
    !orientation_locked(path) && reversal_safe(path, bound)
}

fn collect_node_refs(node: &NodePattern, out: &mut HashSet<String>) {
    let mut node_refs = HashSet::new();
    if let Some(e) = &node.properties {
        relate_ir::expr_vars(e, &mut node_refs);
    }
    if let Some(e) = &node.where_clause {
        relate_ir::expr_vars(e, &mut node_refs);
    }
    if let Some(le) = &node.label_expr {
        relate_ir::label_expr_vars(le, &mut node_refs);
    }
    // An inline predicate on `node` naturally names `node`'s own variable,
    // which is bound when `node` is visited in either direction; only
    // references to *other* pattern variables depend on walk order.
    if let Some(self_var) = &node.variable {
        self_var.with_str(|s| {
            node_refs.remove(s);
        });
    }
    out.extend(node_refs);
}

fn collect_rel_refs(rel: &RelPattern, out: &mut HashSet<String>) {
    let mut rel_refs = HashSet::new();
    if let Some(e) = &rel.properties {
        relate_ir::expr_vars(e, &mut rel_refs);
    }
    if let Some(e) = &rel.where_clause {
        relate_ir::expr_vars(e, &mut rel_refs);
    }
    if let Some(self_var) = &rel.variable {
        self_var.with_str(|s| {
            rel_refs.remove(s);
        });
    }
    out.extend(rel_refs);
}

fn collect_element_refs(elements: &[PatternElement], out: &mut HashSet<String>) {
    for el in elements {
        match el {
            PatternElement::Node(n) => collect_node_refs(n, out),
            PatternElement::Relationship(r) => collect_rel_refs(r, out),
            PatternElement::Quantified(qpp) => {
                if let Some(e) = &qpp.where_clause {
                    relate_ir::expr_vars(e, out);
                }
                collect_element_refs(&qpp.elements, out);
            }
        }
    }
}

/// The reversal's evaluation-order gate — the planner-side twin of the
/// executor's `pattern_self_contained` (ADR-0350): the forward walk binds a
/// pattern's elements left to right, so an element's predicate may legally
/// reference another element's variable and see it bound. Reversing the
/// path evaluates those predicates in the opposite order, so the reference
/// would see an unbound variable — the strict evaluator rejects that
/// (ADR-0335) instead of fabricating null. A path whose element predicates
/// reference a peer pattern variable therefore keeps its written
/// orientation; a variable the surrounding scope already binds is safe in
/// every order.
pub(super) fn reversal_safe(path: &PathPattern, bound: Bound<'_>) -> bool {
    let own =
        |var: &str| relate_ir::path_pattern_vars(path).any(|name| name.with_str(|s| s == var));
    let mut refs = HashSet::new();
    if !path.nodes.is_empty() {
        for node in &path.nodes {
            collect_node_refs(node, &mut refs);
        }
        for rel in &path.rels {
            collect_rel_refs(rel, &mut refs);
        }
    } else {
        collect_element_refs(&path.elements, &mut refs);
    }
    !refs.iter().any(|var| own(var) && !bound(var.as_str()))
}

fn reverse_elements(elements: &mut [PatternElement]) {
    elements.reverse();
    for element in elements {
        match element {
            PatternElement::Node(_) => {}
            PatternElement::Relationship(rel) => {
                rel.direction = rel.direction.flip();
            }
            PatternElement::Quantified(qpp) => {
                reverse_elements(&mut qpp.elements);
            }
        }
    }
}

/// Reverse a linear path pattern in place, flipping its node/relationship
/// sequence, relationship directions, and any reversible quantified element
/// groups.
pub fn reverse_path(path: &mut PathPattern) {
    path.nodes.reverse();
    path.rels.reverse();
    for rel in &mut path.rels {
        rel.direction = rel.direction.flip();
    }
    if path.elements.len() == path.nodes.len() + path.rels.len() || path.nodes.is_empty() {
        reverse_elements(&mut path.elements);
    }
}

/// Extract the hop sequence for an `elements`-backed (quantified) pattern
/// so `direction_cost` can price both orientations with the same `walk_cost`
/// and `walk_uncertainty` model used for compact patterns.
pub(super) fn element_hops(path: &PathPattern, reversed: bool) -> Vec<Hop<'_>> {
    let n = path.elements.len();
    if n < 3 || n.is_multiple_of(2) {
        return Vec::new();
    }
    let step_count = (n - 1) / 2;
    let mut hops = Vec::with_capacity(step_count);
    for step in 0..step_count {
        let (node_idx, edge_idx) = if reversed {
            (n - 1 - 2 * step, n - 2 - 2 * step)
        } else {
            (2 * step, 2 * step + 1)
        };
        let PatternElement::Node(node) = &path.elements[node_idx] else {
            continue;
        };
        match &path.elements[edge_idx] {
            PatternElement::Relationship(rel) => {
                hops.push((node, rel, seed_on_rel_start(rel, reversed)));
            }
            PatternElement::Quantified(qpp) => {
                let rel = if reversed {
                    qpp.elements.iter().rev().find_map(|el| match el {
                        PatternElement::Relationship(r) => Some(r),
                        _ => None,
                    })
                } else {
                    qpp.elements.iter().find_map(|el| match el {
                        PatternElement::Relationship(r) => Some(r),
                        _ => None,
                    })
                };
                if let Some(rel) = rel {
                    hops.push((node, rel, seed_on_rel_start(rel, reversed)));
                }
            }
            PatternElement::Node(_) => {}
        }
    }
    hops
}
