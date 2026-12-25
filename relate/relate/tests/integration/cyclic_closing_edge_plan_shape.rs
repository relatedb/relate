//! `PROFILE` plan-shape, `ExpandInto` / intersection, and zero-memo proofs for
//! cyclic closing edges (2-cycles, reciprocal pairs, and 3-cycles, REL8-4272).

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::run;
use common::values::int;
use relate::{Connection, Value};

fn reciprocal_graph() -> Connection {
    let mut c = connection();
    // 60 users: every even i has reciprocal KNOWS with i+1 and i+2 (mod 60),
    // plus one-way edges to i+3 so non-reciprocal edges are rejected.
    run(&mut c, "UNWIND range(0, 59) AS i CREATE (:User {ID: i})");
    run(
        &mut c,
        "MATCH (a:User), (b:User)
         WHERE b.ID = (a.ID + 1) % 60 OR b.ID = (a.ID + 2) % 60
         CREATE (a)-[:KNOWS]->(b), (b)-[:KNOWS]->(a)",
    );
    run(
        &mut c,
        "MATCH (a:User), (b:User)
         WHERE b.ID = (a.ID + 3) % 60
         CREATE (a)-[:KNOWS]->(b)",
    );
    c
}

#[test]
fn two_cycle_reciprocal_pairs_use_expand_into_intersection_without_memo() {
    let mut c = reciprocal_graph();
    let params = BTreeMap::from([("min_id".to_string(), int(0))]);

    for (query, want) in [
        (
            "MATCH (a:User)-[:KNOWS]->(b:User)-[:KNOWS]->(a) WHERE a.ID < b.ID RETURN count(*) AS n",
            120,
        ),
        (
            "MATCH (b:User)-[:KNOWS]->(a:User)-[:KNOWS]->(b) WHERE b.ID < a.ID RETURN count(*) AS n",
            120,
        ),
        (
            "MATCH (a:User)<-[:KNOWS]-(b:User)<-[:KNOWS]-(a) WHERE a.ID < b.ID RETURN count(*) AS n",
            120,
        ),
        (
            "MATCH (a:User)-[:KNOWS]->(b:User)-[:KNOWS]->(a) WHERE a.ID <> b.ID RETURN count(*) AS n",
            240,
        ),
        (
            "MATCH (a:User WHERE a.ID >= $min_id)-[:KNOWS]->(b:User)-[:KNOWS]->(a) WHERE a.ID < b.ID RETURN count(*) AS n",
            120,
        ),
        (
            "MATCH (a:User)-[:KNOWS]->(b:User)-[:KNOWS]->(a) WHERE a.ID >= 0 AND a.ID < b.ID RETURN count(*) AS n",
            120,
        ),
    ] {
        let res = c
            .query_with_params(&format!("PROFILE {query}"), params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, vec![vec![int(want)]], "{query}");
        let p = plan(&res);
        let probes = tree_metric(p, |m| m.expand_into.probes);
        assert!(
            probes > 0,
            "{query}: expected ExpandInto / intersection probes > 0, got: {p:?}"
        );
        let memo_inserts = tree_metric(p, |m| m.memo.inserts);
        let memo_probes = tree_metric(p, |m| m.memo.probes);
        assert_eq!(
            (memo_probes, memo_inserts),
            (0, 0),
            "{query}: 2-cycle intersection must not build a label memo (probes={memo_probes}, inserts={memo_inserts})"
        );
    }
}

#[test]
fn two_cycle_preserves_parallel_edges_and_excludes_self_edge_reuse() {
    let mut c = connection();
    run(&mut c, "CREATE (a:User {ID: 1}), (b:User {ID: 2})");
    // Two parallel edges a->b, one b->a, plus one self-loop a->a (must not reuse same edge).
    run(
        &mut c,
        "MATCH (a:User {ID: 1}), (b:User {ID: 2})
         CREATE (a)-[:KNOWS]->(b), (a)-[:KNOWS]->(b), (b)-[:KNOWS]->(a), (a)-[:KNOWS]->(a)",
    );
    // Directed 2-cycles from a: 2 (a->b) * 1 (b->a) = 2; from b: 1 * 2 = 2; a->a has only 1 edge so 0.
    let res = run(
        &mut c,
        "MATCH (a:User)-[:KNOWS]->(b:User)-[:KNOWS]->(a) RETURN count(*) AS n",
    );
    assert_eq!(res.rows, vec![vec![Value::Int(4)]]);
}

#[test]
fn three_cycle_closing_edge_uses_expand_into_or_wcoj_without_closing_memo() {
    let mut c = connection();
    run(&mut c, "UNWIND range(0, 29) AS i CREATE (:User {ID: i})");
    run(
        &mut c,
        "MATCH (a:User), (b:User)
         WHERE b.ID = (a.ID + 1) % 30 OR b.ID = (a.ID + 2) % 30
         CREATE (a)-[:KNOWS]->(b)",
    );
    let res = run(
        &mut c,
        "PROFILE MATCH (a:User)-[:KNOWS]->(b:User)-[:KNOWS]->(c:User)-[:KNOWS]->(a)
         WHERE a.ID < b.ID AND b.ID < c.ID
         RETURN count(*) AS n",
    );
    // Each triple (i, i+1, i+2) has edges i->i+1, i+1->i+2, not i+2->i, so 0 directed 3-cycles;
    // verify exact answer and plan shape.
    assert_eq!(res.rows, vec![vec![int(0)]]);
    let p = plan(&res);
    let uses_expand_into = tree_metric(p, |m| m.expand_into.probes) > 0;
    let uses_wcoj = format!("{p:?}").contains("WcojIntersect");
    assert!(
        uses_expand_into || uses_wcoj,
        "3-cycle must use ExpandInto or WcojIntersect: {p:?}"
    );
}
