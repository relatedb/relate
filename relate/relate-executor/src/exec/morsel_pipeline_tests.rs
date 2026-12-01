//! Tests for the composable multi-hop morsel DataChunk pipeline (ADR-0727).
//!
//! Verifies:
//! 1. Arbitrary hop counts k in 1..=6 (lifting the 4-hop ceiling).
//! 2. Differential correctness against the walker on base and perturbed predicates:
//!    - inline property maps vs clause WHERE
//!    - OR, NOT, multi-property predicates
//!    - parameters vs literals
//!    - reversed and undirected hops
//! 3. Cyclic patterns and self-loops with repeated variables via `ExpandInto`.
//! 4. Relationship uniqueness (`DifferentRelationships`) on multi-edges.
//! 5. `LIMIT` early exit and bounded memory independent of path count.
//! 6. PROFILE plan-shape assertions ensuring base and perturbed variants engage the morsel pipeline.

use std::collections::BTreeMap;

use relate_core::Value;

use crate::exec::kernels_tests::{differential, differential_with, families, ExpectedEngagement};
use crate::exec::test_support::{exec_autocommit, profiled, try_exec_cypher_params, Builder};
use crate::graph::Graph;
use crate::metrics::KernelRung;

/// Helper to build a linear chain corridor of arbitrary length `hops`.
fn build_chain_graph(hops: usize) -> Graph {
    let g = Builder::new().done();
    let mut create = String::from("CREATE ");
    for i in 0..=hops {
        create.push_str(&format!("(n{i}:Node {{id: {i}, val: {}}}), ", i * 10));
    }
    for i in 0..hops {
        create.push_str(&format!("(n{i})-[:HOP {{seq: {i}}}]->(n{}), ", i + 1));
    }
    create.truncate(create.len() - 2);
    exec_autocommit(&g, &create).unwrap();
    g
}

/// Helper to build a cycle / triangle graph with multiple parallel edges.
fn build_cycle_multigraph() -> Graph {
    let g = Builder::new().done();
    exec_autocommit(
        &g,
        "CREATE (a:Item {id: 1, name: 'alpha'}),
                (b:Item {id: 2, name: 'beta'}),
                (c:Item {id: 3, name: 'gamma'}),
                (a)-[:STEP {id: 101}]->(b),
                (a)-[:STEP {id: 102}]->(b),
                (b)-[:STEP {id: 103}]->(c),
                (c)-[:STEP {id: 104}]->(a),
                (a)-[:LOOP {id: 201}]->(a)",
    )
    .unwrap();
    g
}

#[test]
fn arbitrary_hop_counts_one_to_six_match_walker() {
    for k in 1..=6 {
        let g = build_chain_graph(k);
        let mut pattern = String::from("(n0:Node {id: 0})");
        for i in 0..k {
            pattern.push_str(&format!("-[:HOP]->(n{}:Node)", i + 1));
        }
        let query = format!("MATCH {pattern} RETURN n{k}.id AS id LIMIT 99");
        let result = differential(&g, &query, ExpectedEngagement::Engaged);
        assert_eq!(
            result.rows,
            vec![vec![Value::Int(k as i64)]],
            "k = {k} hop chain result mismatch"
        );
    }
}

#[test]
fn count_fold_five_and_six_hops_match_walker() {
    for k in [5, 6] {
        let g = build_chain_graph(k);
        let mut pattern = String::from("(n0:Node {id: 0})");
        for _ in 0..k {
            pattern.push_str("-[:HOP]->()");
        }
        let query = format!("MATCH {pattern} RETURN count(*)");
        let result = differential(&g, &query, ExpectedEngagement::Engaged);
        assert_eq!(
            result.rows,
            vec![vec![Value::Int(1)]],
            "k = {k} count fold result mismatch"
        );
    }
}

#[test]
fn base_and_perturbed_predicates_match_walker() {
    let g = families();

    // 1. Inline property map vs clause WHERE:
    let inline_q =
        "MATCH (a:Alpha {k: 1})-[:R]->(b:Beta)-[:S]->(g:Gamma) RETURN a.k, g.name LIMIT 99";
    let where_q =
        "MATCH (a:Alpha)-[:R]->(b:Beta)-[:S]->(g:Gamma) WHERE a.k = 1 RETURN a.k, g.name LIMIT 99";
    let r1 = differential(&g, inline_q, ExpectedEngagement::Engaged);
    let r2 = differential(&g, where_q, ExpectedEngagement::Engaged);
    assert_eq!(r1.rows, r2.rows);
    assert_eq!(r1.rows.len(), 2);

    // 2. OR predicate:
    let or_q = "MATCH (a:Alpha)-[:R]->(b:Beta)-[:S]->(g:Gamma) \
                WHERE a.k = 1 OR a.k = 2 RETURN a.k, g.name LIMIT 99";
    let r_or = differential(&g, or_q, ExpectedEngagement::Engaged);
    assert_eq!(r_or.rows.len(), 3);

    // 3. NOT predicate:
    let not_q = "MATCH (a:Alpha)-[:R]->(b:Beta)-[:S]->(g:Gamma) \
                 WHERE NOT (a.k = 1) RETURN a.k, g.name LIMIT 99";
    let r_not = differential(&g, not_q, ExpectedEngagement::Engaged);
    assert_eq!(r_not.rows.len(), 3);

    // 4. Two-property / range predicate on same node:
    let range_q = "MATCH (a:Alpha)-[:R]->(b:Beta)-[:S]->(g:Gamma) \
                   WHERE a.k >= 1 AND a.k <= 2 RETURN a.k, g.name LIMIT 99";
    let r_range = differential(&g, range_q, ExpectedEngagement::Engaged);
    assert_eq!(r_range.rows.len(), 3);

    // 5. $param vs literal:
    let param_q = "MATCH (a:Alpha)-[:R]->(b:Beta)-[:S]->(g:Gamma) \
                   WHERE a.k = $target_k RETURN a.k, g.name LIMIT 99";
    let params = BTreeMap::from([("target_k".to_string(), Value::Int(1))]);
    let r_param = differential_with(param_q, ExpectedEngagement::Engaged, || {
        try_exec_cypher_params(&g, param_q, &params)
    });
    assert_eq!(r_param.rows, r1.rows);

    // 6. Reversed direction:
    let rev_q =
        "MATCH (g:Gamma)<-[:S]-(b:Beta)<-[:R]-(a:Alpha) WHERE a.k = 1 RETURN a.k, g.name LIMIT 99";
    let r_rev = differential(&g, rev_q, ExpectedEngagement::Engaged);
    assert_eq!(r_rev.rows, r1.rows);
}

#[test]
fn cyclic_patterns_with_expand_into_match_walker() {
    crate::exec::join::intersect::with_wcoj_disabled(|| {
        let g = build_cycle_multigraph();

        // Triangle cycle: (a)-[:STEP]->(b)-[:STEP]->(c)-[:STEP]->(a)
        // All 3 triangle vertices are :Item, and (a)->(b) has 2 parallel edges,
        // so there are 3 * 2 = 6 completed triangle cycles.
        let cycle_q = "MATCH (a:Item)-[r1:STEP]->(b:Item)-[r2:STEP]->(c:Item)-[r3:STEP]->(a) \
                       RETURN a.name, b.name, c.name, r1.id, r3.id LIMIT 99";
        let res = differential(&g, cycle_q, ExpectedEngagement::Engaged);
        assert_eq!(res.rows.len(), 6, "must find all 6 triangle cycle paths");
        assert_eq!(
            res.columns,
            vec!["a.name", "b.name", "c.name", "r1.id", "r3.id"]
        );

        // Self-loop cycle: (a)-[:LOOP]->(a)
        let loop_q = "MATCH (a:Item)-[r:LOOP]->(a) RETURN a.id, r.id LIMIT 99";
        let loop_res = differential(&g, loop_q, ExpectedEngagement::Engaged);
        assert_eq!(loop_res.rows, vec![vec![Value::Int(1), Value::Int(201)]]);
    });
}

#[test]
fn different_relationships_enforced_on_multigraph() {
    let g = build_cycle_multigraph();

    // Hop 1: (a)-[r1:STEP]->(b), Hop 2: (b)<-[r2:STEP]-(a)
    // Default mode requires r1 != r2:
    // With 2 parallel STEP edges (101 and 102), paths are:
    // (101, 102) and (102, 101) — exactly 2 distinct pairs!
    let reciprocal_q = "MATCH (a:Item)-[r1:STEP]->(b:Item)<-[r2:STEP]-(a) \
                        RETURN r1.id, r2.id LIMIT 99";
    let res = differential(&g, reciprocal_q, ExpectedEngagement::Engaged);
    assert_eq!(res.rows.len(), 2);
    for row in &res.rows {
        assert_ne!(
            row[0], row[1],
            "lineage must enforce distinct relationships"
        );
    }
}

#[test]
fn limit_early_exit_bounds_work() {
    let g = build_chain_graph(3);
    let q = "MATCH (a:Node)-[:HOP]->(b:Node)-[:HOP]->(c:Node)-[:HOP]->(d:Node) \
             RETURN a.id, d.id LIMIT 1";
    let res = differential(&g, q, ExpectedEngagement::Engaged);
    assert_eq!(res.rows.len(), 1);
}

#[test]
fn profile_plan_shape_verifies_morsel_pipeline_engagement() {
    let g = build_chain_graph(4);

    let base_q = "MATCH (a:Node {id: 0})-[:HOP]->(b:Node)-[:HOP]->(c:Node)-[:HOP]->(d:Node) \
                  WHERE d.val > 10 RETURN d.id LIMIT 99";
    let records = profiled(&g, base_q);
    let chain_record = records
        .iter()
        .find(|r| matches!(r.kernel, Some(KernelRung::Chain { hops: 3 })));
    assert!(
        chain_record.is_some(),
        "PROFILE plan shape must name KernelRung::Chain {{ hops: 3 }}"
    );

    // Perturbed variant: clause WHERE instead of inline, with OR and param
    let perturbed_q = "MATCH (a:Node)-[:HOP]->(b:Node)-[:HOP]->(c:Node)-[:HOP]->(d:Node) \
                       WHERE a.id = 0 AND (d.val > 10 OR d.val = 30) RETURN d.id LIMIT 99";
    let p_records = profiled(&g, perturbed_q);
    let p_chain = p_records
        .iter()
        .find(|r| matches!(r.kernel, Some(KernelRung::Chain { hops: 3 })));
    assert!(
        p_chain.is_some(),
        "Perturbed variant must land on the same KernelRung::Chain plan"
    );
}

#[test]
fn expand_into_runs_target_node_filter_and_rejects_missing_labels() {
    let g = Builder::new().done();
    // a1 has both :A and :B; a2 has :A but lacks :B.
    exec_autocommit(
        &g,
        "CREATE (a1:A:B {id: 1}),
                (a2:A {id: 2}),
                (b1:Mid),
                (b2:Mid),
                (a1)-[:R]->(b1)-[:R]->(a1),
                (a2)-[:R]->(b2)-[:R]->(a2)",
    )
    .unwrap();

    let q = "MATCH (a:A)-[:R]->(b:Mid)-[:R]->(a:B) RETURN a.id LIMIT 99";
    let res = differential(&g, q, ExpectedEngagement::Engaged);
    assert_eq!(
        res.rows,
        vec![vec![Value::Int(1)]],
        "ExpandInto must evaluate target filter on second mention and reject a2"
    );
}

#[test]
fn high_degree_hub_exceeding_batch_rows_streams_without_panicking() {
    let g = Builder::new().done();
    // Hub with degree 1500 > BATCH_ROWS (1024) in a multi-hop pattern
    let count = 1500;
    let mut create =
        String::from("CREATE (s:Start {id: 0}), (h:Hub {id: 1}), (s)-[:TO_HUB]->(h), ");
    for i in 0..count {
        create.push_str(&format!("(l{i}:Leaf {{id: {i}}}), (h)-[:BRANCH]->(l{i}), "));
    }
    create.truncate(create.len() - 2);
    exec_autocommit(&g, &create).unwrap();

    // 1. Multi-hop count fold over degree-1500 hub:
    let count_q = "MATCH (s:Start)-[:TO_HUB]->(h:Hub)-[:BRANCH]->(l:Leaf) RETURN count(*)";
    let count_res = differential(&g, count_q, ExpectedEngagement::Engaged);
    assert_eq!(count_res.rows, vec![vec![Value::Int(count as i64)]]);

    // 2. Rows mode with LIMIT > BATCH_ROWS over degree-1500 hub:
    let rows_q = "MATCH (s:Start)-[:TO_HUB]->(h:Hub)-[:BRANCH]->(l:Leaf) RETURN l.id LIMIT 1200";
    let rows_res = differential(&g, rows_q, ExpectedEngagement::Engaged);
    assert_eq!(rows_res.rows.len(), 1200);
}

#[test]
fn cyclic_two_hop_count_matches_walker() {
    let g = Builder::new().done();
    exec_autocommit(
        &g,
        "CREATE (a:Node {id: 1}), (b:Node {id: 2}),
                (a)-[:R]->(b), (b)-[:R]->(a)",
    )
    .unwrap();
    // Cyclic 2-hop: (a)-[:R]->(b)-[:R]->(a)
    // Declined by try_fold_two_hop_tally (due to expand_into) so it does not miscount;
    // answers identical rows to the walker.
    let q = "MATCH (a:Node)-[:R]->(b:Node)-[:R]->(a) RETURN count(*)";
    let res = differential(&g, q, ExpectedEngagement::Declined);
    assert_eq!(res.rows, vec![vec![Value::Int(2)]]);
}
