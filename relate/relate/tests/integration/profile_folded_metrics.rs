//! PROFILE metric attribution for folded `MATCH` + `WITH`/`RETURN` aggregates
//! and fused multi-`MATCH` WCOJ runs: every executed operator carries
//! `ClauseMetrics` (no silent `None` gaps that render as `-` in `--mode table`
//! or break `--mode speedscope`), while elapsed time, store reads, and retained
//! output memory are never double-counted.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_executed_node, find_executed_nodes_where, metrics, plan};
use relate::{ClauseMetrics, PlanNode, QueryResult, Value};

/// Assert every executed operator in the PROFILE plan tree carries metrics
/// (skipping display-only fused breakdown steps and batched subquery bodies,
/// which `find_executed_nodes_where` filters via `executed_children()`).
fn assert_every_executed_operator_has_metrics(tree: &PlanNode) {
    let missing = find_executed_nodes_where(tree, |node| metrics(node).is_none());
    assert!(
        missing.is_empty(),
        "executed operators carry no PROFILE metrics: {missing:#?} in {tree:#?}",
    );
}

/// Assert the retained-row memory invariant: non-empty outputs charge bytes,
/// empty outputs retain nothing.
fn assert_retained_memory(m: &ClauseMetrics, label: &str) {
    if m.rows > 0 {
        assert!(
            m.memory_bytes > 0,
            "retained output rows carry memory bytes: {label}: {m:?}"
        );
    } else {
        assert_eq!(m.memory_bytes, 0, "{label}: {m:?}");
    }
}

/// Run `query` plain and under `PROFILE`, assert row parity, row count, and
/// complete executed-operator metrics, returning the profiled result for
/// operator-specific assertions.
fn profiled_matches_plain(
    conn: &mut relate::Connection,
    query: &str,
    params: &BTreeMap<String, Value>,
    expected_len: usize,
) -> QueryResult {
    let plain = conn.query_with_params(query, params.clone()).unwrap();
    let profiled = conn
        .query_with_params(&format!("PROFILE {query}"), params.clone())
        .unwrap();
    assert_eq!(profiled.rows, plain.rows, "PROFILE changed rows: {query}");
    assert_eq!(profiled.rows.len(), expected_len, "row count: {query}");
    assert_every_executed_operator_has_metrics(plan(&profiled));
    profiled
}

fn seed_people_and_projects(conn: &mut relate::Connection) {
    conn.query(
        "CREATE (a:Person {name: 'Ada'}), (g:Person {name: 'Grace'}), \
         (r:Project {name: 'relate'}), (s:Project {name: 'solo'}), \
         (a)-[:WORKS_ON]->(r), (g)-[:WORKS_ON]->(r), (a)-[:WORKS_ON]->(s)",
    )
    .unwrap();
}

#[test]
fn profile_folded_with_aggregation_records_every_operator_metrics() {
    let mut conn = connection();
    seed_people_and_projects(&mut conn);

    // Base query from #1482 plus syntactic perturbations (reversed edge,
    // parameter threshold, clause WHERE on MATCH, WITH without WHERE,
    // filtered-to-empty WITH WHERE) — every one must produce the exact same
    // answer as the unprofiled run and stamp PROFILE metrics on every operator.
    let empty = BTreeMap::new();
    let mut params = BTreeMap::new();
    params.insert("min".to_string(), Value::Int(1));

    let cases = [
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > 1 \
             RETURN proj.name AS project, people",
            &empty,
            1usize,
        ),
        (
            "MATCH (proj:Project)<-[:WORKS_ON]-(p:Person) \
             WITH proj, count(p) AS people WHERE people > 1 \
             RETURN proj.name AS project, people",
            &empty,
            1,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > $min \
             RETURN proj.name AS project, people",
            &params,
            1,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people \
             RETURN proj.name AS project, people ORDER BY project",
            &empty,
            2,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > 99 \
             RETURN proj.name AS project, people",
            &empty,
            0,
        ),
    ];

    for (query, qparams, expected_len) in cases {
        let profiled = profiled_matches_plain(&mut conn, query, qparams, expected_len);
        let tree = plan(&profiled);

        let agg = find_executed_node(tree, "EagerAggregation").expect("EagerAggregation operator");
        let agg_m = metrics(agg).expect("EagerAggregation metrics");
        assert_eq!(agg_m.rows, expected_len as u64, "{query}: {agg_m:?}");
        assert_eq!(
            agg_m.db_hits, 0,
            "folded aggregation must not double-count db_hits: {query}"
        );
        assert_retained_memory(agg_m, query);

        let expand = find_executed_node(tree, "Expand").expect("Expand operator");
        let expand_m = metrics(expand).expect("Expand metrics");
        assert!(expand_m.time_ns > 0, "Expand elapsed time: {query}");
        assert!(expand_m.db_hits > 0, "Expand db_hits: {query}");
        assert_eq!(
            expand_m.memory_bytes, 0,
            "folded Expand does not materialize intermediate rows: {query}"
        );
    }
}

#[test]
fn profile_folded_root_return_aggregation_records_every_operator_metrics() {
    let mut conn = connection();
    seed_people_and_projects(&mut conn);
    conn.query("CREATE (x:Node {id: 1})-[:KNOWS]->(y:Node {id: 2})-[:KNOWS]->(z:Node {id: 3})")
        .unwrap();

    let empty = BTreeMap::new();
    let queries = [
        // Grouped root RETURN agg (morsel_agg fold).
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             RETURN proj.name AS project, count(p) AS people ORDER BY project",
            2usize,
        ),
        // Ungrouped root RETURN count (morsel_count / degree_count fold).
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) RETURN count(p) AS total",
            1,
        ),
        // Two-hop tally fold.
        (
            "MATCH (a:Node)-[:KNOWS]->(b:Node)-[:KNOWS]->(c:Node) RETURN count(*) AS n",
            1,
        ),
        // Multi-clause optional-star fold (`consumed_after = 2`).
        (
            "MATCH (a:Node) OPTIONAL MATCH (a)-[:KNOWS]->(b:Node) RETURN count(*) AS n",
            1,
        ),
        // Empty-match ungrouped count (still produces 1 row: count = 0).
        (
            "MATCH (a:Missing)-[:WORKS_ON]->(b:Project) RETURN count(a) AS n",
            1,
        ),
        // Empty-match grouped count (0 output rows).
        (
            "MATCH (a:Missing)-[:WORKS_ON]->(b:Project) RETURN b.name, count(a) AS n",
            0,
        ),
    ];

    for (query, expected_len) in queries {
        let profiled = profiled_matches_plain(&mut conn, query, &empty, expected_len);
        let tree = plan(&profiled);

        let root_m = metrics(tree).expect("root EagerAggregation metrics");
        assert_eq!(root_m.rows, expected_len as u64, "{query}: {root_m:?}");
        assert_eq!(root_m.db_hits, 0, "{query}: {root_m:?}");
        assert_retained_memory(root_m, query);
    }
}

#[test]
fn profile_fused_wcoj_records_every_operator_metrics() {
    let mut conn = connection();
    conn.query("CREATE (a:N {id: 1})-[:K]->(b:N {id: 2})-[:K]->(c:N {id: 3})-[:K]->(a)")
        .unwrap();

    let empty = BTreeMap::new();
    let queries = [
        // Fused WCOJ counting fold (`consumed_after = 3`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN count(*) AS tri",
            1usize,
        ),
        // Fused WCOJ non-count unstreamed (`k = 3`, `try_fused_wcoj_arm`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN a.id AS a, b.id AS b, c.id AS c ORDER BY a, b, c",
            3,
        ),
        // Fused WCOJ feeding grouped aggregation (`MatchConsumer::Fold`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN a.id AS a, count(b) AS deg ORDER BY a",
            3,
        ),
        // Fused WCOJ feeding an intermediate WITH (`MatchConsumer::Chain`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             WITH a, b, c WHERE a.id >= 2 RETURN a.id AS a ORDER BY a",
            2,
        ),
    ];

    for (query, expected_len) in queries {
        let profiled = profiled_matches_plain(&mut conn, query, &empty, expected_len);
        let tree = plan(&profiled);

        // Verify the WCOJ leaf Expand carries the store work without
        // double-counting across the fused sibling Expand nodes.
        let expand_db_hits: Vec<u64> =
            find_executed_nodes_where(tree, |node| node.operator == "Expand")
                .into_iter()
                .map(|node| metrics(node).expect("Expand metrics").db_hits)
                .collect();
        assert_eq!(expand_db_hits.len(), 3, "three Expand operators: {query}");
        assert_eq!(
            expand_db_hits.iter().copied().filter(|&h| h > 0).count(),
            1,
            "exactly one Expand records the fused WCOJ db_hits: {query}: {expand_db_hits:?}"
        );
    }
}
