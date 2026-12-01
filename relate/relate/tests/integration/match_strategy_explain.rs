//! `EXPLAIN` parity tests for planner-owned cost-based `MatchStrategy` selection (ADR-0737).

use std::collections::BTreeMap;

use crate::common;
use relate::{PlanNode, Value};

fn collect_match_details<'a>(node: &'a PlanNode, out: &mut Vec<&'a str>) {
    if node.details.contains("strategy: ") {
        out.push(node.details.as_str());
    }
    for child in &node.children {
        collect_match_details(child, out);
    }
}

fn match_details(root: &PlanNode) -> Vec<&str> {
    let mut out = Vec::new();
    collect_match_details(root, &mut out);
    out
}

fn seed_shape_a(conn: &mut relate::Connection) {
    conn.query("CREATE INDEX interest_name FOR (i:Interest) ON (i.name)")
        .unwrap();
    conn.query("UNWIND range(0, 499) AS id CREATE (:Person {id: id, name: 'p_' + toString(id)})")
        .unwrap();
    conn.query(
        "MATCH (p:Person) \
         UNWIND [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] AS offset \
         MATCH (q:Person {id: (p.id + offset * 7) % 500}) \
         CREATE (p)-[:KNOWS]->(q)",
    )
    .unwrap();
    conn.query(
        "UNWIND range(0, 49) AS id \
         CREATE (:Interest {id: id, name: CASE WHEN id = 0 THEN 'Rust' ELSE 'topic_' + toString(id) END})",
    )
    .unwrap();
    conn.query(
        "MATCH (p:Person) \
         WITH p, CASE WHEN p.id < 10 THEN 0 ELSE 1 + (p.id % 49) END AS iid \
         MATCH (i:Interest {id: iid}) \
         CREATE (p)-[:HAS_INTEREST]->(i)",
    )
    .unwrap();
}

fn seed_shape_b(conn: &mut relate::Connection) {
    conn.query("CREATE INDEX person_name FOR (p:Person) ON (p.name)")
        .unwrap();
    conn.query(
        "UNWIND range(0, 499) AS id \
         CREATE (:Person {id: id, name: CASE WHEN id = 0 THEN 'Alice' ELSE 'p_' + toString(id) END})",
    )
    .unwrap();
    conn.query(
        "MATCH (p:Person) \
         UNWIND [1, 2] AS offset \
         MATCH (q:Person {id: (p.id + offset) % 500}) \
         CREATE (p)-[:KNOWS]->(q)",
    )
    .unwrap();
    conn.query(
        "UNWIND range(0, 499) AS id \
         CREATE (:Interest {id: id, name: 'topic_' + toString(id)})",
    )
    .unwrap();
    conn.query(
        "MATCH (p:Person) \
         UNWIND [0, 1, 2, 3] AS k \
         MATCH (i:Interest {id: (p.id + k) % 500}) \
         CREATE (p)-[:HAS_INTEREST]->(i)",
    )
    .unwrap();
}

#[test]
fn explain_reports_junction_split_vs_frontier_nfa_and_perturbations() {
    let mut conn_a = common::connection();
    seed_shape_a(&mut conn_a);

    let clause_where =
        "EXPLAIN MATCH (p:Person)-[:KNOWS*1..2]->(f:Person)-[:HAS_INTEREST]->(i:Interest) \
                        WHERE i.name = 'Rust' RETURN p, i";
    let inline_where =
        "EXPLAIN MATCH (p:Person)-[:KNOWS*1..2]->(f:Person)-[:HAS_INTEREST]->(i:Interest {name: 'Rust'}) \
         RETURN p, i";
    let param_where =
        "EXPLAIN MATCH (p:Person)-[:KNOWS*1..2]->(f:Person)-[:HAS_INTEREST]->(i:Interest) \
                       WHERE i.name = $topic RETURN p, i";

    for q in [clause_where, inline_where] {
        let res = conn_a.query(q).unwrap();
        let details = match_details(common::plan(&res));
        assert!(
            details
                .iter()
                .any(|d| d.contains("strategy: HashJoinJunctionSplit")),
            "expected HashJoinJunctionSplit in EXPLAIN details for {q}, got {details:?}"
        );
    }

    let params = BTreeMap::from([("topic".to_string(), Value::String("Rust".into()))]);
    let res_param = conn_a.query_with_params(param_where, params).unwrap();
    let details_param = match_details(common::plan(&res_param));
    assert!(
        details_param
            .iter()
            .any(|d| d.contains("strategy: HashJoinJunctionSplit")),
        "expected HashJoinJunctionSplit for parameterized query, got {details_param:?}"
    );

    // Flipped cardinalities (Shape B): tiny anchored Person + 500 unselective Interests.
    let mut conn_b = common::connection();
    seed_shape_b(&mut conn_b);
    let q_b = "EXPLAIN MATCH (p:Person {name: 'Alice'})-[:KNOWS*1..2]->(f:Person)-[:HAS_INTEREST]->(i:Interest) \
               RETURN p, i";
    let res_b = conn_b.query(q_b).unwrap();
    let details_b = match_details(common::plan(&res_b));
    assert!(
        details_b
            .iter()
            .any(|d| d.contains("strategy: FrontierNfa")),
        "expected FrontierNfa in EXPLAIN details for Shape B, got {details_b:?}"
    );
}

#[test]
fn explain_reports_cross_clause_hash_join_vs_morsel_pipeline() {
    let mut conn_a = common::connection();
    seed_shape_a(&mut conn_a);

    let q_a = "EXPLAIN MATCH (p:Person) WITH p \
               MATCH (p)-[:HAS_INTEREST]->(i:Interest) WHERE i.name = 'Rust' \
               RETURN count(p) AS c";
    let res_a = conn_a.query(q_a).unwrap();
    let details_a = match_details(common::plan(&res_a));
    assert!(
        details_a
            .iter()
            .any(|d| d.contains("strategy: HashJoinCrossClause")),
        "expected HashJoinCrossClause in EXPLAIN details for Shape A, got {details_a:?}"
    );

    let mut conn_b = common::connection();
    seed_shape_b(&mut conn_b);
    let q_b = "EXPLAIN MATCH (p:Person) WITH p LIMIT 2 \
               MATCH (p)-[:HAS_INTEREST]->(i:Interest) \
               RETURN count(i) AS c";
    let res_b = conn_b.query(q_b).unwrap();
    let details_b = match_details(common::plan(&res_b));
    assert!(
        details_b
            .iter()
            .all(|d| !d.contains("strategy: HashJoinCrossClause")),
        "expected no HashJoinCrossClause in EXPLAIN details for Shape B, got {details_b:?}"
    );
    assert!(
        details_b
            .iter()
            .any(|d| d.contains("strategy: MorselPipeline")),
        "expected MorselPipeline in EXPLAIN details for Shape B, got {details_b:?}"
    );
}

#[test]
fn explain_reports_wcoj_intersect_on_cyclic_patterns_and_perturbations() {
    let mut conn = common::connection();
    conn.query("UNWIND range(0, 19) AS id CREATE (:Person {id: id, name: 'p_' + toString(id)})")
        .unwrap();
    conn.query(
        "MATCH (a:Person), (b:Person) WHERE b.id = (a.id + 1) % 20 CREATE (a)-[:KNOWS]->(b)",
    )
    .unwrap();
    conn.query(
        "MATCH (a:Person), (b:Person) WHERE b.id = (a.id + 2) % 20 CREATE (a)-[:KNOWS]->(b)",
    )
    .unwrap();

    let queries = [
        "EXPLAIN MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        "EXPLAIN MATCH (a:Person)-[:KNOWS]->(b:Person), (b)-[:KNOWS]->(c:Person), (a)-[:KNOWS]->(c) RETURN count(*)",
        "EXPLAIN MATCH (a:Person {name: 'p_0'})-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN a, b, c",
        "EXPLAIN MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) WHERE a.name = 'p_0' RETURN a, b, c",
        "EXPLAIN MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person), (a)-[:KNOWS]->(d:Person)-[:KNOWS]->(c) RETURN count(*)",
    ];
    for q in queries {
        let res = conn.query(q).unwrap();
        let details = match_details(common::plan(&res));
        assert!(
            details
                .iter()
                .any(|d| d.contains("strategy: WcojIntersect")),
            "expected WcojIntersect in EXPLAIN details for {q}, got {details:?}"
        );
    }

    let params = BTreeMap::from([("who".to_string(), Value::String("p_0".into()))]);
    let res_param = conn
        .query_with_params(
            "EXPLAIN MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) \
                     WHERE a.name = $who RETURN a, b, c",
            params,
        )
        .unwrap();
    let details_param = match_details(common::plan(&res_param));
    assert!(
        details_param
            .iter()
            .any(|d| d.contains("strategy: WcojIntersect")),
        "expected WcojIntersect for parameterized query, got {details_param:?}"
    );
}
