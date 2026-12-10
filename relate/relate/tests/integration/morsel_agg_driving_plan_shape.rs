//! `PROFILE` plan-shape and differential proofs for multi-row driving tables
//! in `morsel_agg` (`WITH u MATCH (u)-...` and `UNWIND ... AS id MATCH
//! (u:Label {id: id})-...`, REL8-2223).

use crate::common;

use common::plan::{find_node, plan, served};
use common::rows::{rows, run};
use common::values::int;
use relate::Connection;

fn social_graph() -> Connection {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE INDEX person_id FOR (p:Person) ON (p.id)");
    run(
        &mut c,
        "UNWIND range(1, 20) AS i CREATE (:Person {id: i, active: i % 2 = 0})",
    );
    // Dense 2-hop graph with self-loop on id=1 and shared middle nodes.
    run(
        &mut c,
        "MATCH (a:Person), (b:Person)
         WHERE (a.id <= 5 AND b.id >= 6 AND b.id <= 12)
            OR (a.id >= 6 AND a.id <= 12 AND b.id >= 13 AND b.id <= 20)
            OR (a.id = 1 AND b.id = 1)
         CREATE (a)-[:KNOWS]->(b)",
    );
    c
}

#[test]
fn multi_row_with_and_unwind_driving_tables_stay_off_walker_and_match_exact_counts() {
    let mut c = social_graph();

    // 1. Multi-row WITH u + 2-hop ungrouped count(*)
    let q_with_ungrouped = "MATCH (u:Person) WHERE u.id IN [1, 2, 3]
        WITH u
        MATCH (u)-[:KNOWS]->(b)-[:KNOWS]->(c)
        RETURN count(*) AS c";
    let res = run(&mut c, &format!("PROFILE {q_with_ungrouped}"));
    let tree = plan(&res);
    let expand = find_node(tree, "Expand")
        .unwrap_or_else(|| panic!("expected Expand operator for 2-hop MATCH: {tree:?}"));
    let metrics = expand.metrics.as_ref().expect("Expand metrics");
    assert!(
        metrics.kernel.is_none(),
        "multi-row WITH 2-hop count(*) must not decline to walker: {expand:?}"
    );
    assert_eq!(
        metrics.reads.hops, 0,
        "MorselAggDegreePlan::Terminal must fold terminal hop to O(1) degree lookups: {expand:?}"
    );
    assert!(
        metrics.db_hits < 175,
        "expected O(first-hop) db_hits < 175 paths, got {}",
        metrics.db_hits
    );
    // id=1: 7 edges to 6..12 (each has 8 out = 56) + self-loop 1->1 (7 non-self out = 7) = 63
    // id=2: 7 * 8 = 56; id=3: 7 * 8 = 56; total = 175
    assert_eq!(res.rows, vec![vec![int(175)]]);

    // 2. Multi-row WITH u + 2-hop grouped RETURN u.id, count(c)
    let q_with_grouped = "MATCH (u:Person) WHERE u.id IN [1, 2, 3]
        WITH u
        MATCH (u)-[:KNOWS]->(b)-[:KNOWS]->(c)
        RETURN u.id AS id, count(c) AS c ORDER BY id";
    let res = run(&mut c, &format!("PROFILE {q_with_grouped}"));
    let tree = plan(&res);
    let expand = find_node(tree, "Expand")
        .unwrap_or_else(|| panic!("expected Expand operator for grouped 2-hop MATCH: {tree:?}"));
    let metrics = expand.metrics.as_ref().expect("Expand metrics");
    assert!(
        metrics.kernel.is_none(),
        "multi-row WITH 2-hop grouped count must not decline to walker: {expand:?}"
    );
    assert_eq!(
        metrics.reads.hops, 0,
        "grouped 2-hop count must fold terminal hop via MorselAggDegreePlan::Terminal: {expand:?}"
    );
    assert_eq!(
        res.rows,
        vec![
            vec![int(1), int(63)],
            vec![int(2), int(56)],
            vec![int(3), int(56)],
        ]
    );

    // 3. Multi-row UNWIND + inline {id: id} index seek + 2-hop count(*)
    let q_unwind_inline = "UNWIND [1, 2, 3, 999, null] AS id
        MATCH (u:Person {id: id})-[:KNOWS]->(b)-[:KNOWS]->(c)
        RETURN count(*) AS c";
    let res = run(&mut c, &format!("PROFILE {q_unwind_inline}"));
    let tree = plan(&res);
    assert!(
        served(tree).is_none(),
        "UNWIND inline-prop 2-hop count(*) must not decline to walker: {tree:?}"
    );
    assert_eq!(res.rows, vec![vec![int(175)]]);

    // 4. Multi-row UNWIND + WHERE u.id = id + static filter + duplicate ids
    let q_unwind_where = "UNWIND [2, 2, 3] AS id
        MATCH (u:Person)-[:KNOWS]->(b)-[:KNOWS]->(c)
        WHERE u.id = id AND u.active = true
        RETURN count(*) AS c";
    let res = run(&mut c, &format!("PROFILE {q_unwind_where}"));
    let tree = plan(&res);
    assert!(
        served(tree).is_none(),
        "UNWIND WHERE-prop 2-hop count(*) must not decline to walker: {tree:?}"
    );
    // id=2 is active (twice -> 2 * 56 = 112), id=3 is not active (0)
    assert_eq!(res.rows, vec![vec![int(112)]]);

    // 5. Multi-row WITH u + 1-hop count(*)
    let q_one_hop = rows(
        &mut c,
        "MATCH (u:Person) WHERE u.id IN [1, 2, 3]
         WITH u
         MATCH (u)-[:KNOWS]->(b)
         RETURN u.id AS id, count(b) AS c ORDER BY id",
    );
    assert_eq!(
        q_one_hop,
        vec![
            vec![int(1), int(8)],
            vec![int(2), int(7)],
            vec![int(3), int(7)],
        ]
    );
}
