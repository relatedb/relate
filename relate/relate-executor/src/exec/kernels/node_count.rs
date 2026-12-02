//! Fast 0-hop range-indexed count fold: answers
//! `MATCH (n:<labels>) WHERE n.<prop> <cmp> <bound> RETURN count(*)` (and
//! `count(n)`, including static label disjunctions like `:Person|Post`) directly
//! from declared range indexes without building `HashSet` candidate vectors,
//! re-reading nodes into `Row`s, or running `EagerAggregation`.
//!
//! Declines (`Ok(None)`) whenever any guard fails (active write scratch
//! overlay, missing range index on an arm, unbounded temporal postings, non-zero
//! hops, inline properties/WHERE, pre-bound variable, multiple conjuncts, or
//! non-count return), leaving every other path untouched.

use relate_core::Result;
use relate_ir::{Clause, NodePattern, PatternElement};

use crate::graph::RangeSeek;
use crate::pattern_walk::{binding, leaf_seek, Binding, Seek};

use super::super::agg_fold::FoldedReturn;
use super::super::match_folds::FoldCtx;
use super::super::pushdown::flatten_and_owned;

#[cfg(test)]
use std::cell::Cell;

#[cfg(test)]
thread_local! {
    static NODE_COUNT_FOLDS: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
fn note_node_count_fold() {
    NODE_COUNT_FOLDS.with(|n| n.set(n.get() + 1));
}

#[cfg(test)]
pub(crate) fn take_node_count_folds() -> u64 {
    NODE_COUNT_FOLDS.with(|n| n.replace(0))
}

/// Label conjunction arms represented as owned strings for storage index lookup:
/// either `DisjunctionArms` for `:A|B` / `(:A&:C)|:B` or a single non-empty
/// static conjunction arm.
fn arm_labels(np: &NodePattern) -> Option<Vec<Vec<String>>> {
    if let Some(arms) = np.static_disjunction_arms() {
        let out: Vec<Vec<String>> = arms
            .arms()
            .map(|arm| arm.map(|label| label.to_string()).collect())
            .collect();
        return (!out.is_empty()).then_some(out);
    }
    if np.has_static_labels() && !np.labels.is_empty() {
        return Some(vec![np
            .label_names()
            .map(|label| label.to_string())
            .collect()]);
    }
    None
}

/// Fold entry on `ANY_MODE_RUNGS`: `clauses` starts at `MATCH` followed by a
/// single non-DISTINCT `count(*)` / `count(var)` `RETURN`.
pub(crate) fn try_fold_node_count(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    if super::kernels_stood_down(ctx.graph.base()) {
        return Ok(None);
    }
    let [entering] = ctx.rows else {
        return Ok(None);
    };
    let Some(Clause::Match {
        optional: false,
        match_mode: _,
        patterns,
        where_clause,
        using_index: _,
        using_join: _,
        search: None,
    }) = ctx.clauses.first()
    else {
        return Ok(None);
    };
    let [pattern] = patterns.as_slice() else {
        return Ok(None);
    };
    if pattern.variable.is_some()
        || pattern.subpath_variable.is_some()
        || pattern.where_clause.is_some()
        || !pattern.rels.is_empty()
        || (!pattern.elements.is_empty()
            && !matches!(pattern.elements.as_slice(), [PatternElement::Node(_)]))
    {
        return Ok(None);
    }
    let [np] = pattern.nodes.as_slice() else {
        return Ok(None);
    };
    if np.force_scan || np.properties.is_some() || np.where_clause.is_some() {
        return Ok(None);
    }
    let Binding::Unbound(var) = binding(np, entering) else {
        return Ok(None);
    };
    let Some(arms) = arm_labels(np) else {
        return Ok(None);
    };
    let Some(item) = super::counted_return(ctx.clauses.get(1), pattern) else {
        return Ok(None);
    };
    let Some(where_expr) = where_clause else {
        return Ok(None);
    };
    let conjuncts = flatten_and_owned(where_expr);
    let [conjunct] = conjuncts.as_slice() else {
        return Ok(None);
    };
    let Some(Seek::Range(key, RangeSeek::Cmp { op, bound })) =
        leaf_seek(var, conjunct, ctx.graph, entering, ctx.params)
    else {
        return Ok(None);
    };
    let Some(matched) = ctx.graph.count_range_arms(&arms, &key, op, &bound)? else {
        return Ok(None);
    };
    #[cfg(test)]
    note_node_count_fold();
    Ok(super::count_fold_tail(ctx.graph, matched as u128, item))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use relate_core::Value;

    use crate::exec::test_support::{exec_autocommit, exec_cypher_on, exec_write, write_scratch};
    use crate::graph::Graph;
    use crate::overlay::ExecGraph;

    use super::super::with_kernels_disabled;
    use super::take_node_count_folds;

    fn count_with_graph(g: &Graph, cypher: &str, params: &BTreeMap<String, Value>) -> i64 {
        let eg = ExecGraph::read(g);
        let parsed = relate_front::parse_and_lower(cypher).unwrap();
        let planned = relate_planner::plan(parsed, &mut |_| false).unwrap();
        let res = crate::exec::execute(
            &eg,
            &crate::exec::ExecRequest::new(&planned, params, cypher),
        )
        .unwrap();
        match &res.rows[0][0] {
            Value::Int(n) => *n,
            other => panic!("expected Int count, got {other:?}"),
        }
    }

    #[test]
    fn disjunction_dual_label_and_single_label_match_fallback() {
        let g = Graph::default();
        g.begin_write().unwrap();
        // Person-only: ids 10, 20, 100
        for id in [10, 20, 100] {
            g.create_node(
                vec!["Person".into()],
                BTreeMap::from([("id".into(), Value::Int(id))]),
            )
            .unwrap();
        }
        // Post-only: ids 15, 200
        for id in [15, 200] {
            g.create_node(
                vec!["Post".into()],
                BTreeMap::from([("id".into(), Value::Int(id))]),
            )
            .unwrap();
        }
        // Dual-labeled Person:Post: ids 25 (counted once), 150 (excluded)
        for id in [25, 150] {
            g.create_node(
                vec!["Person".into(), "Post".into()],
                BTreeMap::from([("id".into(), Value::Int(id))]),
            )
            .unwrap();
        }
        // Conjunction arm test: Extra&(Person|Post) (Person:Extra id 6, Post:Extra id 7)
        g.create_node(
            vec!["Person".into(), "Extra".into()],
            BTreeMap::from([("id".into(), Value::Int(6))]),
        )
        .unwrap();
        g.create_node(
            vec!["Post".into(), "Extra".into()],
            BTreeMap::from([("id".into(), Value::Int(7))]),
        )
        .unwrap();
        g.commit_write();
        exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
        exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

        let cases = [
            "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN count(*) AS n",
            "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN count(n) AS n",
            "MATCH (n:Person) WHERE n.id < $maxId RETURN count(*) AS n",
            "MATCH (n:Post) WHERE n.id <= $maxId RETURN count(*) AS n",
            "MATCH (n:Extra&(Person|Post)) WHERE n.id < $maxId RETURN count(*) AS n",
        ];

        for bound in [0i64, 15, 25, 30, 500] {
            let params = BTreeMap::from([("maxId".into(), Value::Int(bound))]);
            for cypher in cases {
                let _ = take_node_count_folds();
                let fast = count_with_graph(&g, cypher, &params);
                assert_eq!(
                    take_node_count_folds(),
                    1,
                    "expected fold on {cypher} with maxId={bound}"
                );
                let fallback = with_kernels_disabled(|| count_with_graph(&g, cypher, &params));
                assert_eq!(fast, fallback, "mismatch on {cypher} with maxId={bound}");
            }
        }
    }

    #[test]
    fn dual_labeled_node_rejected_by_first_arm_still_counts_in_second_arm() {
        let g = Graph::default();
        g.begin_write().unwrap();
        // Arm 1 is :Shared&:A, Arm 2 is :Shared&:B.
        // Give :A many nodes without :Shared so :Shared is chosen as `best_lid` on Arm 1,
        // forcing Arm 1 to examine the :Shared&:B node (id 5) and reject it via `has_labels`.
        for i in 10..30 {
            g.create_node(
                vec!["A".into()],
                BTreeMap::from([("id".into(), Value::Int(i))]),
            )
            .unwrap();
        }
        g.create_node(
            vec!["Shared".into(), "B".into()],
            BTreeMap::from([("id".into(), Value::Int(5))]),
        )
        .unwrap();
        g.commit_write();
        exec_autocommit(&g, "CREATE RANGE INDEX shared_id FOR (n:Shared) ON (n.id)").unwrap();
        exec_autocommit(&g, "CREATE RANGE INDEX a_id FOR (n:A) ON (n.id)").unwrap();
        exec_autocommit(&g, "CREATE RANGE INDEX b_id FOR (n:B) ON (n.id)").unwrap();

        let cypher = "MATCH (n:Shared&(A|B)) WHERE n.id < 40 RETURN count(*) AS n";
        let _ = take_node_count_folds();
        let fast = count_with_graph(&g, cypher, &BTreeMap::new());
        assert_eq!(take_node_count_folds(), 1);
        assert_eq!(fast, 1);
        let fallback = with_kernels_disabled(|| count_with_graph(&g, cypher, &BTreeMap::new()));
        assert_eq!(fast, fallback);
    }

    #[test]
    fn declines_under_active_write_scratch() {
        let g = Graph::default();
        g.begin_write().unwrap();
        g.create_node(
            vec!["Person".into()],
            BTreeMap::from([("id".into(), Value::Int(1))]),
        )
        .unwrap();
        g.commit_write();
        exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
        exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

        let scratch = write_scratch(&g);
        exec_write(&g, &scratch, "CREATE (:Post {id: 2})").unwrap();
        let eg = ExecGraph::write(&g, &scratch);
        let _ = take_node_count_folds();
        let res = exec_cypher_on(
            &eg,
            "MATCH (n:Person|Post) WHERE n.id < 10 RETURN count(*) AS n",
        );
        assert_eq!(take_node_count_folds(), 0);
        assert_eq!(res.rows[0][0], Value::Int(2));
    }

    #[test]
    fn mixed_crossover_seek_union_matches_fallback_for_rows() {
        let g = Graph::default();
        g.begin_write().unwrap();
        // 40 :Person nodes with ids 0..40 (30 of 40 pass -> exceeds 25% crossover at < 30; 20 of 40 at < 20)
        for id in 0..40 {
            g.create_node(
                vec!["Person".into()],
                BTreeMap::from([("id".into(), Value::Int(id))]),
            )
            .unwrap();
        }
        // 200 :Post nodes with ids 0..200 (20 of 200 pass n.id < 20 -> under crossover)
        for id in 0..200 {
            g.create_node(
                vec!["Post".into()],
                BTreeMap::from([("id".into(), Value::Int(id))]),
            )
            .unwrap();
        }
        g.commit_write();
        exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
        exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

        let cypher = "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN n.id AS id ORDER BY id";
        let params = BTreeMap::from([("maxId".into(), Value::Int(20))]);
        let eg = ExecGraph::read(&g);
        let parsed = relate_front::parse_and_lower(cypher).unwrap();
        let planned = relate_planner::plan(parsed, &mut |_| false).unwrap();
        let fast = crate::exec::execute(
            &eg,
            &crate::exec::ExecRequest::new(&planned, &params, cypher),
        )
        .unwrap();
        assert_eq!(fast.rows.len(), 40);
        assert_eq!(fast.rows[0][0], Value::Int(0));
        assert_eq!(fast.rows[39][0], Value::Int(19));
    }
}
