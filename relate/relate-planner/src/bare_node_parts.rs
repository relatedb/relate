//! A bare node part of a comma-separated `MATCH` that a relationship part
//! reuses is that node's constraint, not a pattern of its own.
//!
//! `MATCH (f:Person), (f)-[:FOLLOWS]->(p:Person)` and
//! `MATCH (f:Person)-[:FOLLOWS]->(p:Person)` bind the same rows: the
//! bare `(f:Person)` only restricts the node the second part names `f`.
//! Left as two patterns the clause plans as a two-pattern join (a
//! `Walker`, or a hash join the cost model may not pick) and the
//! aggregate path fold declines it; absorbed into the relationship part
//! it is one pattern, so every rung that serves the single-pattern
//! spelling serves it too — no new operator.
//!
//! The absorbed node merges by [`NodePattern::merged_with`] (labels
//! union, one property map). A part is left alone when:
//! - its variable is not reused by a relationship part — an unshared bare
//!   node is a cross product and stays one;
//! - either node carries an inline `WHERE`, or both carry a property map
//!   (the merge is not one node pattern);
//! - the part binds a path value, or the clause is `OPTIONAL`, carries a
//!   `SEARCH`, or the target holds a quantified group, a path mode or
//!   selector, or a shortest-path function.

use relate_ir::{Clause, NodePattern, PathPattern};

/// Absorb every bare node part of each plain `MATCH` in `clauses` into the
/// relationship part that reuses its variable.
pub(crate) fn absorb_bare_node_parts(clauses: &mut [Clause]) {
    for clause in clauses {
        if let Clause::Match {
            optional: false,
            patterns,
            search: None,
            ..
        } = clause
        {
            while absorb_one(patterns) {}
        }
    }
}

/// The bare part's single node, when `pattern` is a plain bare node with a
/// variable.
fn bare_node(pattern: &PathPattern) -> Option<&NodePattern> {
    let [node] = pattern.nodes.as_slice() else {
        return None;
    };
    let plain = pattern.rels.is_empty()
        && !pattern.has_path_name()
        && !pattern.is_shortest_path_function
        && pattern.has_compact_alternating_elements();
    (plain && node.variable.is_some()).then_some(node)
}

/// Whether `pattern` is a relationship part a node can be merged into: the
/// compact and lossless views correspond one to one and nothing path-level
/// rides on it.
fn absorbs_into(pattern: &PathPattern) -> bool {
    !pattern.rels.is_empty()
        && !pattern.is_shortest_path_function
        && pattern.has_compact_alternating_elements()
}

/// Merge the first absorbable bare part into its target and drop it;
/// whether one was absorbed.
fn absorb_one(patterns: &mut Vec<PathPattern>) -> bool {
    for bare_at in 0..patterns.len() {
        let Some(bare) = bare_node(&patterns[bare_at]) else {
            continue;
        };
        for target_at in 0..patterns.len() {
            if target_at == bare_at || !absorbs_into(&patterns[target_at]) {
                continue;
            }
            let target = &patterns[target_at];
            let Some(node_at) = target
                .nodes
                .iter()
                .position(|n| n.variable == bare.variable)
            else {
                continue;
            };
            let Some(merged) = target.nodes[node_at].merged_with(bare) else {
                continue;
            };
            patterns[target_at].replace_node(node_at, merged);
            patterns.remove(bare_at);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use relate_ir::Clause;

    /// The pattern list of the first `MATCH` of a planned statement, each
    /// pattern as its node variables.
    fn parts(query: &str) -> Vec<Vec<String>> {
        let plan = crate::plan_of(query);
        let [part] = plan.parts.as_slice() else {
            panic!("expected one part");
        };
        let Some(Clause::Match { patterns, .. }) = part
            .clauses
            .iter()
            .find(|c| matches!(c, Clause::Match { .. }))
        else {
            panic!("no MATCH");
        };
        patterns
            .iter()
            .map(|p| {
                p.nodes
                    .iter()
                    .map(|n| n.variable.as_ref().map_or(String::new(), |v| v.to_string()))
                    .collect()
            })
            .collect()
    }

    fn labels_of(query: &str, var: &str) -> Vec<String> {
        let plan = crate::plan_of(query);
        let Some(Clause::Match { patterns, .. }) = plan.parts[0]
            .clauses
            .iter()
            .find(|c| matches!(c, Clause::Match { .. }))
        else {
            panic!("no MATCH");
        };
        patterns
            .iter()
            .flat_map(|p| p.nodes.iter())
            .find(|n| n.variable.as_ref().is_some_and(|v| v == var))
            .map(|n| n.labels.iter().map(|(l, _)| l.to_string()).collect())
            .expect("the node")
    }

    #[test]
    fn a_bare_node_before_its_relationship_part_is_absorbed() {
        let q = "MATCH (f:Person), (f)-[:R]->(p:Person) RETURN count(f)";
        assert_eq!(parts(q), [["f", "p"]]);
        assert_eq!(labels_of(q, "f"), ["Person"]);
    }

    #[test]
    fn a_bare_node_the_relationship_part_ends_on_is_absorbed() {
        let q = "MATCH (p:Person), (f:Person)-[:R]->(p) RETURN count(f)";
        assert_eq!(parts(q), [["f", "p"]]);
        assert_eq!(labels_of(q, "p"), ["Person"]);
    }

    #[test]
    fn two_bare_nodes_and_a_relationship_part_become_one_pattern() {
        let q = "MATCH (f:Person), (p:Person), (f)-[:R]->(p) RETURN count(f)";
        assert_eq!(parts(q), [["f", "p"]]);
        assert_eq!(labels_of(q, "f"), ["Person"]);
        assert_eq!(labels_of(q, "p"), ["Person"]);
    }

    #[test]
    fn labels_union_on_the_absorbing_node() {
        let q = "MATCH (f:A), (f:B)-[:R]->(p) RETURN count(f)";
        assert_eq!(parts(q), [["f", "p"]]);
        assert_eq!(labels_of(q, "f"), ["B", "A"]);
    }

    #[test]
    fn an_unshared_bare_node_stays_a_cross_product() {
        assert_eq!(
            parts("MATCH (x:Person), (a)-[:R]->(b) RETURN count(*)"),
            [vec!["x"], vec!["a", "b"]]
        );
    }

    #[test]
    fn two_property_maps_decline_the_merge() {
        assert_eq!(
            parts("MATCH (f {id: 1}), (f {id: 1})-[:R]->(p) RETURN count(*)"),
            [vec!["f"], vec!["f", "p"]]
        );
    }

    #[test]
    fn an_inline_where_declines_the_merge() {
        assert_eq!(
            parts("MATCH (f:A WHERE f.x > 1), (f)-[:R]->(p) RETURN count(*)"),
            [vec!["f"], vec!["f", "p"]]
        );
    }

    #[test]
    fn a_named_path_part_is_not_absorbed() {
        assert_eq!(
            parts("MATCH q = (f:A), (f)-[:R]->(p) RETURN count(*)"),
            [vec!["f"], vec!["f", "p"]]
        );
    }

    #[test]
    fn an_optional_match_is_left_whole() {
        let plan = crate::plan_of("OPTIONAL MATCH (f:A), (f)-[:R]->(p) RETURN count(*)");
        let Some(Clause::Match { patterns, .. }) = plan.parts[0].clauses.first() else {
            panic!("no MATCH");
        };
        assert_eq!(patterns.len(), 2);
    }

    #[test]
    fn a_quantified_target_is_not_absorbed_into() {
        assert_eq!(
            parts("MATCH (f:A), (f) ((a)-[:R]->(b))+ (p) RETURN count(*)").len(),
            2
        );
    }
}
