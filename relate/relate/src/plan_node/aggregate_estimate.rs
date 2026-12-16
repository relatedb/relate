//! The estimate of a grouping or paging projection: how many rows an
//! aggregation, a `DISTINCT` or a `LIMIT` hands on (ADR-0708). The
//! formulas live in the planner (`relate_planner::group_count`,
//! `distinct_after_filter`); this module reads their inputs — the input
//! operator's estimate, each key's distinct count — off the plan tree and
//! the store's statistics.
//!
//! The input estimate is trusted only where it is the clause's output: a
//! `MATCH` estimate is its start element's rows (ADR-0708), which is the
//! output only for a pattern with no relationship. After an expansion the
//! output size needs the pattern's own estimate (degree statistics, a
//! separate lane), so the grouping over it declines rather than model a
//! number that can be an order of magnitude off — `MATCH (a)-[:F]->(b)
//! RETURN b.id, count(a)` groups only the few `b` that have an edge.
//!
//! Nothing is fabricated: a key the statistics cannot price (an
//! expression, an unlabeled variable, an unmeasured property), a `WITH …
//! WHERE` filter, or a non-literal `SKIP`/`LIMIT` leaves the operator
//! without an estimate, as before. The result carries the weaker
//! provenance of its input and of the key statistics: it is a model, never
//! a measurement.

use relate_ir::{is_agg_expr, var_prop_named, Clause, Expr, Projection};
use relate_model::wire::EstimateProvenance;
use relate_names::{LabelId, NamedToken, SmallName};
use relate_planner::{distinct_after_filter, group_count};

use super::estimate::PlanEstimate;
use crate::stats::PlanStats;

/// The single static label each earlier `MATCH` node variable carries.
fn variable_labels(preceding: &[Clause]) -> Vec<(&SmallName, &NamedToken<LabelId>)> {
    preceding
        .iter()
        .filter_map(|clause| match clause {
            Clause::Match { patterns, .. } => Some(patterns),
            _ => None,
        })
        .flat_map(|patterns| patterns.iter().flat_map(|path| path.nodes.iter()))
        .filter_map(|node| match (&node.variable, node.labels.as_slice()) {
            (Some(var), [label]) => Some((var, label)),
            _ => None,
        })
        .collect()
}

/// One grouping key's distinct count over `input` rows and the provenance
/// of that figure: a node variable has one value per node of its label
/// (the label's rows); `var.key` has the key's distinct values over the
/// label. Both are then thinned to the values `input` rows can still carry
/// ([`distinct_after_filter`]).
fn key_distinct(
    key: &Expr,
    labels: &[(&SmallName, &NamedToken<LabelId>)],
    input: u64,
    stats: &dyn PlanStats,
) -> Option<(u64, EstimateProvenance)> {
    let label_of = |var: &SmallName| {
        labels
            .iter()
            .rev()
            .find(|(v, _)| *v == var)
            .map(|(_, l)| *l)
    };
    let (distinct, total, provenance) = match (key, var_prop_named(key)) {
        (Expr::Variable(var), _) => {
            let rows = stats.label_rows(label_of(var)?)?;
            (rows, rows, EstimateProvenance::Measured)
        }
        (_, Some((var, property))) => {
            let key_stats = stats.key_stats(label_of(var)?, &property)?;
            (
                key_stats.distinct,
                key_stats.count,
                EstimateProvenance::Statistic,
            )
        }
        _ => return None,
    };
    Some((
        distinct_after_filter(distinct, total, input.min(total)),
        provenance,
    ))
}

/// Whether the estimate the preceding clause left is that clause's output
/// size: the part's one node-only `MATCH` (start element = output; a later
/// `MATCH` multiplies the rows of what came before, so only the first
/// clause qualifies), or a projection (whose estimate this module
/// derived). Anything else — an expanding `MATCH` — keeps only its start
/// element's rows.
fn input_is_output(preceding: &[Clause]) -> bool {
    match preceding.last() {
        Some(Clause::Match { patterns, .. }) => {
            preceding.len() == 1 && patterns.iter().all(|path| path.rels.is_empty())
        }
        // Only a `WITH` can precede another projection in a part: a
        // `RETURN` is the part's concluding clause.
        Some(Clause::With { .. }) => true,
        _ => false,
    }
}

/// A literal non-negative `SKIP`/`LIMIT` bound, `None` for anything else.
fn literal_bound(expr: &Expr) -> Option<u64> {
    match expr {
        Expr::Int(value) => u64::try_from(*value).ok(),
        _ => None,
    }
}

/// The estimate of a `WITH`/`RETURN` projection over an input estimated at
/// `input`, with `preceding` the clauses before it in the same part.
pub(super) fn projection_estimate(
    clause: &Clause,
    input: Option<PlanEstimate>,
    preceding: &[Clause],
    stats: &dyn PlanStats,
) -> Option<PlanEstimate> {
    let (distinct, group_by, items, skip, limit, filtered) = match clause {
        Clause::With {
            distinct,
            group_by,
            items,
            skip,
            limit,
            where_clause,
            ..
        } => (
            *distinct,
            group_by.as_deref(),
            items,
            skip.as_ref(),
            limit.as_ref(),
            where_clause.is_some(),
        ),
        Clause::Return {
            distinct,
            group_by,
            items,
            skip,
            limit,
            ..
        } => (
            *distinct,
            group_by.as_deref(),
            items,
            skip.as_ref(),
            limit.as_ref(),
            false,
        ),
        _ => return None,
    };
    // A `WITH … WHERE` filter has no selectivity here: decline rather than
    // pass the input through.
    let input = input.filter(|_| !filtered && input_is_output(preceding))?;
    let grouped = group_by.is_some() || items.iter().any(|item| is_agg_expr(&item.expr));
    let mut estimate = if grouped || distinct {
        grouped_estimate(input, group_by, items, grouped, preceding, stats)?
    } else if limit.is_some() {
        input
    } else {
        return None;
    };
    if let Some(skip) = skip {
        estimate.rows = estimate.rows.saturating_sub(literal_bound(skip)?);
    }
    if let Some(limit) = limit {
        estimate.rows = estimate.rows.min(literal_bound(limit)?);
    }
    Some(estimate)
}

/// The rows of a grouping (`GROUP BY` / aggregation) or `DISTINCT`
/// projection: the keys are the explicit `GROUP BY` list, else the
/// non-aggregating items (all items for a plain `DISTINCT`). No key — a
/// global aggregate — declines: its one row needs no model.
fn grouped_estimate(
    input: PlanEstimate,
    group_by: Option<&[Expr]>,
    items: &[Projection],
    grouped: bool,
    preceding: &[Clause],
    stats: &dyn PlanStats,
) -> Option<PlanEstimate> {
    let keys: Vec<&Expr> = match group_by {
        Some(list) => list.iter().collect(),
        None => items
            .iter()
            .filter(|item| !grouped || !is_agg_expr(&item.expr))
            .map(|item| &item.expr)
            .collect(),
    };
    if keys.is_empty() {
        return None;
    }
    let labels = variable_labels(preceding);
    let mut provenance = input.provenance.max(EstimateProvenance::Statistic);
    let mut distincts = Vec::with_capacity(keys.len());
    for key in keys {
        let (distinct, key_provenance) = key_distinct(key, &labels, input.rows, stats)?;
        provenance = provenance.max(key_provenance);
        distincts.push(distinct);
    }
    Some(PlanEstimate {
        rows: group_count(input.rows, &distincts),
        provenance,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use relate_model::wire::EstimateProvenance;

    use super::super::fixtures::{seeking, Seeking};
    use super::super::{stage_tree, BuildCursor, PlanNode, StagePos};

    fn stats() -> Seeking {
        seeking(&[("Person", 1000), ("City", 50)], &[], &[], BTreeMap::new())
            .with_key_stats(&[("Person", "age", 1000, 50), ("Person", "id", 1000, 1000)])
    }

    /// The root operator's estimate of a planned statement.
    fn root_of(cypher: &str, stats: &Seeking) -> PlanNode {
        let query = relate_front::parse_and_lower(cypher).unwrap();
        let plan = relate_planner::plan(query, &mut |_| false).unwrap();
        let mut cursor = BuildCursor::default();
        stage_tree(&plan, StagePos::stage(1), None, stats, &mut cursor)
    }

    /// 1000 persons over 50 ages: 1000 draws fill all 50 groups
    /// (`50 * (1 - e^-20)`).
    #[test]
    fn a_grouped_key_is_priced_from_its_distinct_count() {
        let root = root_of("MATCH (p:Person) RETURN p.age, count(*)", &stats());
        assert_eq!(root.estimated_rows(), Some(50));
        let estimate = root.estimate.expect("an estimate");
        assert_eq!(estimate.provenance, EstimateProvenance::Statistic);
    }

    /// A node variable has one value per node of its label.
    #[test]
    fn a_node_variable_key_has_the_labels_rows() {
        let root = root_of("MATCH (p:Person) RETURN p, count(*)", &stats());
        assert_eq!(root.estimated_rows(), Some(632));
    }

    /// `DISTINCT` over one key reads the key like a grouping.
    #[test]
    fn distinct_prices_every_item_as_a_key() {
        let root = root_of("MATCH (p:Person) RETURN DISTINCT p.age", &stats());
        assert_eq!(root.estimated_rows(), Some(50));
    }

    /// The window bounds the groups: min(50, 3).
    #[test]
    fn a_top_k_window_caps_the_groups() {
        let root = root_of(
            "MATCH (p:Person) RETURN p.age AS a, count(*) AS n ORDER BY n DESC LIMIT 3",
            &stats(),
        );
        assert_eq!(root.estimated_rows(), Some(3));
    }

    /// A paging projection with no grouping passes its input through the
    /// window: min(1000, 10).
    #[test]
    fn a_limit_over_a_plain_projection_caps_the_input() {
        let root = root_of("MATCH (p:Person) RETURN p.age LIMIT 10", &stats());
        assert_eq!(root.estimated_rows(), Some(10));
    }

    /// `SKIP` drops rows first: min(max(50 - 45, 0), 10).
    #[test]
    fn a_skip_precedes_the_limit() {
        let root = root_of(
            "MATCH (p:Person) RETURN p.age, count(*) SKIP 45 LIMIT 10",
            &stats(),
        );
        assert_eq!(root.estimated_rows(), Some(5));
    }

    /// An unmeasured key, an expression key and a global aggregate carry no
    /// estimate: nothing is fabricated.
    #[test]
    fn what_the_statistics_cannot_price_stays_unestimated() {
        let stats = stats();
        for cypher in [
            "MATCH (p:Person) RETURN p.name, count(*)",
            "MATCH (p:Person) RETURN p.age + 1, count(*)",
            "MATCH (p:Person) RETURN count(*)",
            "MATCH (p:Person) RETURN p.age",
        ] {
            assert_eq!(root_of(cypher, &stats).estimated_rows(), None, "{cypher}");
        }
    }

    /// An expanding `MATCH` keeps only its start element's rows as its
    /// estimate, so a grouping over it declines.
    #[test]
    fn a_grouping_over_an_expansion_declines() {
        let root = root_of(
            "MATCH (a:Person)-[:F]->(b:Person) RETURN b.age, count(a)",
            &stats(),
        );
        assert_eq!(root.estimated_rows(), None);
    }

    /// A `WITH` aggregation's estimate feeds the `RETURN` window above it.
    #[test]
    fn a_window_over_an_estimated_with_keeps_the_estimate() {
        let root = root_of(
            "MATCH (p:Person) WITH p.age AS a, count(*) AS n RETURN a, n LIMIT 7",
            &stats(),
        );
        assert_eq!(root.estimated_rows(), Some(7));
        assert_eq!(root.children[0].estimated_rows(), Some(50));
    }

    /// A later `MATCH` multiplies the rows before it, so its start-element
    /// estimate is not the input's size: the grouping declines.
    #[test]
    fn a_grouping_after_a_second_match_declines() {
        let root = root_of(
            "MATCH (c:City) MATCH (p:Person) RETURN p.age, count(*)",
            &stats(),
        );
        assert_eq!(root.estimated_rows(), None);
    }

    /// A `WITH … WHERE` filter has no selectivity here: it declines.
    #[test]
    fn a_filtering_with_declines() {
        let root = root_of(
            "MATCH (p:Person) WITH p.age AS a, count(*) AS n WHERE n > 1 RETURN a",
            &stats(),
        );
        assert_eq!(root.children[0].estimated_rows(), None);
    }
}
