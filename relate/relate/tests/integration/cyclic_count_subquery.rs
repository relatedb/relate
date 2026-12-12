//! Cyclic `count { ... }` termination and parity tests (REL8-2971):
//!
//! 1. Exact Cypher 25 trail counts are preserved on diamonds and small cycles.
//! 2. `count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c }` terminates promptly in
//!    pair-bounded BFS on a dense cyclic graph (`K_16`).
//! 3. Bare `count { (a)-[:R]->+(c) }` on a dense cyclic graph (`K_16`, where
//!    trail count exceeds 10^10) terminates promptly with `WalkBudgetExceeded`
//!    instead of hanging indefinitely.

use crate::common::plan::{plan, tree_metric};
use relate::{Database, Value};

#[test]
fn count_subquery_preserves_exact_trail_counts_on_diamond_and_small_cycle() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();

    // Diamond: a -> b -> c, a -> d -> c (2 distinct trails from a to c).
    conn.execute(
        "CREATE (a:N {id: 'a'}), (b:N {id: 'b'}), (c:N {id: 'c'}), (d:N {id: 'd'}), \
         (a)-[:R]->(b)-[:R]->(c), (a)-[:R]->(d)-[:R]->(c)",
    )
    .unwrap();

    let res = conn
        .query(
            "MATCH (a:N {id: 'a'}), (c:N {id: 'c'}) \
             RETURN count { (a)-[:R]->+(c) } AS trails, \
                    count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c } AS distinct_c",
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![Value::Int(2), Value::Int(1)]]);

    // Small 3-cycle: x -> y -> z -> x (from x: 1 trail to y, 1 to z, 1 to x = 3 total).
    conn.execute(
        "CREATE (x:C {id: 0}), (y:C {id: 1}), (z:C {id: 2}), \
         (x)-[:E]->(y)-[:E]->(z)-[:E]->(x)",
    )
    .unwrap();
    let cyc = conn
        .query("MATCH (x:C {id: 0}) RETURN count { (x)-[:E]->+(t) } AS trails")
        .unwrap();
    assert_eq!(cyc.rows, vec![vec![Value::Int(3)]]);
}

#[test]
fn cyclic_count_subquery_distinct_terminates_fast_and_unbounded_trail_explosion_refuses() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();

    // Directed K_16 clique (16 nodes, 240 directed edges):
    // - Distinct reachable nodes from node 0: 16 (including self via 2-cycle).
    // - Distinct trails from node 0: > 10^13 (would hang forever without WALK_BUDGET).
    conn.execute("UNWIND range(0, 15) AS i CREATE (:K {id: i})")
        .unwrap();
    conn.execute("MATCH (u:K), (v:K) WHERE u.id <> v.id CREATE (u)-[:R]->(v)")
        .unwrap();

    // Pair-bounded distinct endpoint count answers promptly and stays bounded
    // in PROFILE db hits (never enumerating the >10^13 trails).
    let distinct = conn
        .query(
            "PROFILE MATCH (a:K {id: 0}) \
             RETURN count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c } AS n",
        )
        .unwrap();
    assert_eq!(distinct.rows, vec![vec![Value::Int(16)]]);
    let db_hits = tree_metric(plan(&distinct), |m| m.db_hits);
    assert!(
        db_hits < 10_000,
        "distinct cyclic count subquery must stay pair-bounded, got {db_hits} db_hits",
    );

    // Bare trail-exact count over the exploding cyclic graph refuses promptly
    // with WalkBudgetExceeded instead of hanging.
    let err = conn
        .query("MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) } AS n")
        .expect_err("exploding QPP trail count on K_16 must fail bounded, never hang");
    assert!(
        err.to_string().contains("WalkBudgetExceeded"),
        "expected WalkBudgetExceeded on bare QPP count subquery, got: {err}"
    );

    // Legacy `*` variable-length syntax on the same cyclic graph also refuses
    // promptly with WalkBudgetExceeded (testing pattern_walk::walk_var_length).
    let err_star = conn
        .query("MATCH (a:K {id: 0}) RETURN count { (a)-[:R*]->(c) } AS n")
        .expect_err("exploding legacy `*` trail count on K_16 must fail bounded, never hang");
    assert!(
        err_star.to_string().contains("WalkBudgetExceeded"),
        "expected WalkBudgetExceeded on legacy `*` count subquery, got: {err_star}"
    );

    // Zero-row emitting variant (`WHERE c.id < 0`, a runtime-false predicate
    // that cannot be constant-folded away) proves the refusal comes from the
    // edge-visit walk budget rather than an output-row memory limit.
    let err_zero_rows = conn
        .query("MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) WHERE c.id < 0 } AS n")
        .expect_err("zero-row cyclic QPP walk on K_16 must fail with WalkBudgetExceeded");
    assert!(
        err_zero_rows.to_string().contains("WalkBudgetExceeded"),
        "expected WalkBudgetExceeded on zero-row cyclic QPP walk, got: {err_zero_rows}"
    );
}
