//! `PROFILE` plan-shape, zero-memo, and bounded-memory proofs for a terminal
//! single-seed hop feeding `ORDER BY … LIMIT` (REL8-4271).

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::{connection, reopened_under};
use common::plan::{plan, tree_metric};
use common::rows::run;
use common::values::int;
use relate::{Connection, Value};

const FANOUT: i64 = 2_500;

fn fanout_graph() -> Connection {
    let mut c = connection();
    run(&mut c, "CREATE INDEX user_id FOR (u:User) ON (u.ID)");
    run(&mut c, "CREATE (:User {ID: 0})");
    run(
        &mut c,
        &format!(
            "MATCH (u:User {{ID: 0}})
             UNWIND range(1, {FANOUT}) AS i
             CREATE (u)-[:KNOWS]->(:User {{ID: i, score: (i * 37) % {FANOUT}}})"
        ),
    );
    c
}

fn has_morsel_pipeline(node: &relate::PlanNode) -> bool {
    (node.details.contains("MorselPipeline")
        && node.metrics.as_ref().is_some_and(|m| m.kernel.is_some()))
        || node.children.iter().any(has_morsel_pipeline)
}

#[test]
fn single_seed_terminal_hop_topk_skips_memo_across_perturbations() {
    let mut c = fanout_graph();
    let params = BTreeMap::from([("id".to_string(), int(0)), ("n".to_string(), int(5))]);
    let asc5: Vec<Vec<Value>> = (1..=5).map(|i| vec![int(i)]).collect();
    let desc5: Vec<Vec<Value>> = ((FANOUT - 4)..=FANOUT)
        .rev()
        .map(|i| vec![int(i)])
        .collect();

    for (query, want) in [
        (
            "MATCH (u:User {ID: $id})-[:KNOWS]->(f:User) RETURN f.ID AS id ORDER BY id LIMIT 5",
            &asc5,
        ),
        (
            "MATCH (u:User {ID: $id})-[:KNOWS]->(f:User) RETURN f.ID AS id ORDER BY id DESC LIMIT 5",
            &desc5,
        ),
        (
            "MATCH (u:User {ID: $id})-[:KNOWS]->(f:User) RETURN f.ID AS id ORDER BY id LIMIT $n",
            &asc5,
        ),
        (
            "MATCH (f:User)<-[:KNOWS]-(u:User {ID: $id}) RETURN f.ID AS id ORDER BY id LIMIT 5",
            &asc5,
        ),
        (
            "MATCH (u:User {ID: 0})-[:KNOWS]->(f:User) RETURN f.ID AS id ORDER BY f.ID LIMIT 5",
            &asc5,
        ),
        (
            "MATCH (u:User)-[:KNOWS]->(f:User) WHERE u.ID = $id RETURN f.ID AS id ORDER BY id LIMIT 5",
            &asc5,
        ),
        (
            "MATCH (u:User WHERE u.ID = $id)-[:KNOWS]->(f:User) RETURN f.ID AS id ORDER BY id LIMIT 5",
            &asc5,
        ),
    ] {
        let res = c
            .query_with_params(&format!("PROFILE {query}"), params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, *want, "{query}");
        let p = plan(&res);
        assert!(
            has_morsel_pipeline(p),
            "{query}: expected MorselPipeline chain kernel, got: {p:?}"
        );
        let probes = tree_metric(p, |m| m.memo.probes);
        let inserts = tree_metric(p, |m| m.memo.inserts);
        assert_eq!(
            (probes, inserts),
            (0, 0),
            "{query}: single-seed terminal hop must not memoize (probes={probes}, inserts={inserts})"
        );
    }
}

#[test]
fn morsel_topk_streams_under_tight_workspace_pool() {
    let (_dir, mut c) = reopened_under(
        512 << 10,
        &[
            "CREATE INDEX user_id FOR (u:User) ON (u.ID)",
            "CREATE (:User {ID: 0})",
            "MATCH (u:User {ID: 0})
             UNWIND range(1, 3000) AS i
             CREATE (u)-[:KNOWS]->(:User {ID: i, pad: 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'})",
        ],
    );
    let res = run(
        &mut c,
        "MATCH (u:User {ID: 0})-[:KNOWS]->(f:User)
         RETURN f.ID AS id, f.pad AS p
         ORDER BY id DESC LIMIT 5",
    );
    assert_eq!(res.rows.len(), 5);
    let ids: Vec<Value> = res.rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids,
        vec![int(3000), int(2999), int(2998), int(2997), int(2996)]
    );
}
