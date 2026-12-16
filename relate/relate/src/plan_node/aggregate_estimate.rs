//! EXPLAIN/PROFILE adapter over the planner's canonical projection estimator
//! ([`relate_planner::projection_rows`], ADR-0708, REL8-2250). Strategy
//! selection (`order::strategy::advance_est_rows`) and EXPLAIN/PROFILE both
//! read the planner's single `VarLabelScope` + `projection_rows` model — this
//! module only maps the planner's provenance into `EstimateProvenance`.

use relate_ir::Clause;
use relate_model::wire::EstimateProvenance;
use relate_planner::{projection_rows, KeyProvenance, ProjectionInputs, VarLabelScope};

use super::estimate::PlanEstimate;
use crate::stats::PlanStats;

/// The EXPLAIN/PROFILE estimate of a `WITH`/`RETURN` projection over an
/// output-sized `input`, delegating the cardinality math and scope lookup to
/// [`relate_planner::projection_rows`].
pub(super) fn projection_estimate(
    clause: &Clause,
    input: PlanEstimate,
    var_labels: &VarLabelScope,
    stats: &dyn PlanStats,
) -> Option<PlanEstimate> {
    let proj = ProjectionInputs::of_clause(clause)?;
    let est = projection_rows(input.rows, &proj, var_labels, stats)?;
    let key_prov = match est.key_provenance {
        KeyProvenance::Measured => EstimateProvenance::Measured,
        KeyProvenance::Statistic => EstimateProvenance::Statistic,
    };
    let grouped_or_distinct = proj.distinct
        || proj.group_by.is_some()
        || proj.items.iter().any(|i| relate_ir::is_agg_expr(&i.expr));
    let provenance = if grouped_or_distinct {
        input
            .provenance
            .max(EstimateProvenance::Statistic)
            .max(key_prov)
    } else {
        input.provenance
    };
    Some(PlanEstimate {
        rows: est.rows,
        provenance,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use relate_model::wire::EstimateProvenance;

    use super::super::fixtures::{seeking, KeyStatSpec, Seeking};
    use super::super::{stage_tree, BuildCursor, PlanNode, StagePos};

    fn stats() -> Seeking {
        seeking(&[("Person", 1000), ("City", 50)], &[], &[], BTreeMap::new()).with_key_stats(&[
            KeyStatSpec {
                label: "Person",
                property: "age",
                count: 1000,
                distinct: 50,
            },
            KeyStatSpec {
                label: "Person",
                property: "id",
                count: 1000,
                distinct: 1000,
            },
        ])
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
