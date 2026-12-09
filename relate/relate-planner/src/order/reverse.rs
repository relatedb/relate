use std::collections::HashSet;

use relate_ir::{NodePattern, PathPattern, PatternElement, QuantifiedPathPattern, RelPattern};

use super::{seed_on_rel_start, Bound, Hop};

/// The implicit variable-length relationship of a reversible quantified group
/// (no subpath variable, no group-level `WHERE`, alternating `[Node, Rel, Node,
/// ...]` with no named interior variables, properties, or rel `WHERE`). Covers
/// every unnamed var-length (`-[:R*m..n]->`) and postfixed quantifier
/// (`-[:R]->{m,n}`) as well as unnamed parenthesized groups.
fn reversible_var_length_rel(qpp: &QuantifiedPathPattern) -> Option<&RelPattern> {
    qpp.implicit_var_length_rel()
        .filter(|r| r.variable.is_none() && r.properties.is_none() && r.where_clause.is_none())
}

/// Decompose a reversible single-quantifier `elements`-backed chain
/// `[Node, Quantified(qpp), Node]` (with no path-level GPM features) into its
/// `(first, rel, last)` parts. Multi-step mixed chains stay on
/// `order/junction.rs` so junction splitting and mid-node predicate pruning
/// keep their written orientation.
fn reversible_element_parts(
    path: &PathPattern,
) -> Option<(&NodePattern, &RelPattern, &NodePattern)> {
    if path.has_path_level_gpm() {
        return None;
    }
    let [PatternElement::Node(first), PatternElement::Quantified(qpp), PatternElement::Node(last)] =
        path.elements.as_slice()
    else {
        return None;
    };
    let rel = reversible_var_length_rel(qpp)?;
    Some((first, rel, last))
}

/// Whether `path` is a reversible single-quantifier `elements`-backed chain.
fn has_reversible_quantified_elements(path: &PathPattern) -> bool {
    reversible_element_parts(path).is_some()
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
    let own = |var: &str| {
        relate_ir::path_pattern_vars(path).any(|name| name.with_str(|s| s == var))
            || path.elements.iter().any(|el| {
                let mut hit = false;
                relate_ir::each_element_binding_name(el, &mut |name| {
                    hit |= name.with_str(|s| s == var);
                });
                hit
            })
    };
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

/// Extract the hop for a reversible single-quantifier `elements`-backed pattern
/// (`[Node, Quantified(qpp), Node]`) so `direction_cost` can price both
/// orientations with the same `walk_cost` and `walk_uncertainty` model used
/// for compact patterns.
pub(super) fn element_hops(path: &PathPattern, reversed: bool) -> Option<Hop<'_>> {
    let (first, rel, last) = reversible_element_parts(path)?;
    let seed = if reversed { last } else { first };
    Some(Hop::new(seed, rel, seed_on_rel_start(rel, reversed)))
}

/// Oriented hop iterator for a compact `PathPattern` (written or reversed)
/// carrying its exact hop count via [`ExactSizeIterator`].
pub(super) struct CompactHops<'a> {
    nodes: std::slice::Iter<'a, NodePattern>,
    rels: std::slice::Iter<'a, RelPattern>,
    reversed: bool,
}

impl<'a> Iterator for CompactHops<'a> {
    type Item = Hop<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (node, rel) = if self.reversed {
            (self.nodes.next_back()?, self.rels.next_back()?)
        } else {
            (self.nodes.next()?, self.rels.next()?)
        };
        Some(Hop::new(node, rel, seed_on_rel_start(rel, self.reversed)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.rels.len().min(self.nodes.len());
        (len, Some(len))
    }
}

impl ExactSizeIterator for CompactHops<'_> {}

/// Oriented hop iterator for a compact `PathPattern` (written or reversed).
pub(super) fn compact_hops(path: &PathPattern, reversed: bool) -> CompactHops<'_> {
    CompactHops {
        nodes: path.nodes.iter(),
        rels: path.rels.iter(),
        reversed,
    }
}
