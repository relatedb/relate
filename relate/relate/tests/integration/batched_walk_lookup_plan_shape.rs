//! `PROFILE` plan-shape and answer-parity proofs for batched per-morsel
//! node-table guards + `LabelSetBitmap` probes across general walk operators
//! (`FrontierNfa`, `Route` / `Search`, and `MorselPipeline`, REL8-4288).

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, rung, served, strategy_of, tree_metric};
use common::rows::run;
use common::values::int;
use relate::{Connection, KernelRung, Value};

fn walk_graph() -> Connection {
    let mut c = connection();
    run(&mut c, "CREATE INDEX user_id FOR (u:User) ON (u.ID)");
    // Chain of 10 :User nodes (0->1->...->9) plus decoy :Bot side branches
    // (User(i) -> Bot(100+i) -> User(i+3)) that form shorter paths unless the
    // interior/target :User static-label bitmap rejects :Bot.
    run(
        &mut c,
        "UNWIND range(0, 9) AS i CREATE (:User {ID: i}), (:Bot {ID: 100 + i})",
    );
    run(
        &mut c,
        "MATCH (a:User), (b:User) WHERE b.ID = a.ID + 1 CREATE (a)-[:KNOWS]->(b)",
    );
    run(
        &mut c,
        "MATCH (a:User), (b:Bot) WHERE b.ID = 100 + a.ID CREATE (a)-[:KNOWS]->(b)",
    );
    run(
        &mut c,
        "MATCH (b:Bot), (c:User) WHERE c.ID = (b.ID - 100) + 3 CREATE (b)-[:KNOWS]->(c)",
    );
    c
}

#[test]
fn frontier_reachability_preserves_operator_and_label_filtering_across_perturbations() {
    let mut c = walk_graph();
    let params = BTreeMap::from([("id".to_string(), int(0))]);

    // From User(0), 2..4 hops ending on :User reaches Users 2, 3, 4, 5, 6 (via :User chain
    // and :Bot shortcuts) while rejecting every :Bot endpoint (count = 5).
    for query in [
        "MATCH (a:User {ID: $id})-[:KNOWS*2..4]->(b:User) RETURN count(DISTINCT b) AS n",
        "MATCH (a:User {ID: 0})-[:KNOWS*2..4]->(b:User) RETURN count(DISTINCT b) AS n",
        "MATCH (a:User)-[:KNOWS*2..4]->(b:User) WHERE a.ID = $id RETURN count(DISTINCT b) AS n",
        "MATCH (b:User)<-[:KNOWS*2..4]-(a:User {ID: $id}) RETURN count(DISTINCT b) AS n",
    ] {
        let res = c
            .query_with_params(&format!("PROFILE {query}"), params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, vec![vec![int(5)]], "{query}");
        let p = plan(&res);
        let frontier_levels = tree_metric(p, |m| m.frontier.levels);
        assert!(
            frontier_levels > 0,
            "{query}: expected FrontierNfa levels > 0, got: {p:?}"
        );
    }
}

#[test]
fn shortest_route_preserves_operator_and_interior_label_bitmap_across_perturbations() {
    let mut c = walk_graph();
    let params = BTreeMap::from([("a".to_string(), int(0)), ("b".to_string(), int(4))]);

    // Direct :User chain 0->1->2->3->4 has length 4.
    // Decoy :Bot shortcut 0->Bot(100)->3->4 has length 3 and must be rejected by the
    // interior :User static-label bitmap.
    let expected = vec![vec![Value::List(
        vec![int(0), int(1), int(2), int(3), int(4)].into(),
    )]];
    for query in [
        "MATCH p = ANY SHORTEST (a:User {ID: $a})((:User)-[:KNOWS]->(:User)){1,5}(b:User {ID: $b}) RETURN [n IN nodes(p) | n.ID] AS ids",
        "MATCH p = ANY SHORTEST (a:User {ID: 0})((:User)-[:KNOWS]->(:User)){1,5}(b:User {ID: 4}) RETURN [n IN nodes(p) | n.ID] AS ids",
        "MATCH p = ANY SHORTEST (a:User)((:User)-[:KNOWS]->(:User)){1,5}(b:User) WHERE a.ID = $a AND b.ID = $b RETURN [n IN nodes(p) | n.ID] AS ids",
        "MATCH p = ANY SHORTEST (b:User {ID: $b})((:User)<-[:KNOWS]-(:User)){1,5}(a:User {ID: $a}) RETURN [n IN reverse(nodes(p)) | n.ID] AS ids",
    ] {
        let res = c
            .query_with_params(&format!("PROFILE {query}"), params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, expected, "{query}");
        let p = plan(&res);
        let node = served(p).expect("a rung served the MATCH clause");
        assert_eq!(
            rung(node),
            Some(KernelRung::ShortestRoute),
            "{query}: expected ShortestRoute, got: {p:?}"
        );
    }
}

#[test]
fn morsel_pipeline_label_bitmap_preserves_operator_and_answers() {
    let mut c = walk_graph();
    let params = BTreeMap::from([("id".to_string(), int(0))]);

    // Only 0 -> User(1) -> User(2) passes the interior :User label filter (not 0 -> Bot(100) -> User(3)).
    for query in [
        "MATCH (a:User {ID: $id})-[:KNOWS]->(m:User)-[:KNOWS]->(b:User) RETURN b.ID AS id",
        "MATCH (a:User {ID: 0})-[:KNOWS]->(m:User)-[:KNOWS]->(b:User) RETURN b.ID AS id",
        "MATCH (a:User)-[:KNOWS]->(m:User)-[:KNOWS]->(b:User) WHERE a.ID = $id RETURN b.ID AS id",
        "MATCH (b:User)<-[:KNOWS]-(m:User)<-[:KNOWS]-(a:User {ID: $id}) RETURN b.ID AS id",
    ] {
        let res = c
            .query_with_params(&format!("PROFILE {query}"), params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, vec![vec![int(2)]], "{query}");
        let p = plan(&res);
        let node = served(p).expect("a rung served the MATCH clause");
        assert_eq!(
            strategy_of(node),
            Some("MorselPipeline"),
            "{query}: expected MorselPipeline, got: {p:?}"
        );
    }
}
