//! Cyclic `count { ... }` termination and parity tests (REL8-2971, ADR-0911):
//!
//! 1. Exact Cypher 25 trail counts are preserved on diamonds and small cycles.
//! 2. `count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c }` terminates promptly in
//!    pair-bounded BFS on a dense cyclic graph (`K_16`).
//! 3. Bare `count { (a)-[:R]->+(c) }`, legacy `count { (a)-[:R*]->(c) }`, and
//!    zero-row filtered variants on `K_16` refuse promptly with
//!    `WalkBudgetExceeded` instead of hanging indefinitely.

use crate::common::fixtures::connection;
use crate::common::plan::{plan, tree_metric};
use crate::common::rows::{assert_rejected, run};
use relate::Value;

/// Build a directed `K_16` clique (16 nodes, 240 directed `:R` edges):
/// 16 distinct reachable nodes from node 0 (including self via 2-cycle), while
/// the number of distinct edge trails from node 0 exceeds `10^13`.
fn k16_connection() -> relate::Connection {
    let mut conn = connection();
    run(&mut conn, "UNWIND range(0, 15) AS i CREATE (:K {id: i})");
    run(
        &mut conn,
        "MATCH (u:K), (v:K) WHERE u.id <> v.id CREATE (u)-[:R]->(v)",
    );
    conn
}

#[test]
fn count_subquery_preserves_exact_trail_counts_on_diamond_and_small_cycle() {
    let mut conn = connection();

    // Diamond: a -> b -> c, a -> d -> c (2 distinct trails from a to c).
    run(
        &mut conn,
        "CREATE (a:N {id: 'a'}), (b:N {id: 'b'}), (c:N {id: 'c'}), (d:N {id: 'd'}), \
         (a)-[:R]->(b)-[:R]->(c), (a)-[:R]->(d)-[:R]->(c)",
    );

    let res = conn
        .query(
            "MATCH (a:N {id: 'a'}), (c:N {id: 'c'}) \
             RETURN count { (a)-[:R]->+(c) } AS trails, \
                    count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c } AS distinct_c",
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![Value::Int(2), Value::Int(1)]]);

    // Small 3-cycle: x -> y -> z -> x (from x: 1 trail to y, 1 to z, 1 to x = 3 total).
    run(
        &mut conn,
        "CREATE (x:C {id: 0}), (y:C {id: 1}), (z:C {id: 2}), \
         (x)-[:E]->(y)-[:E]->(z)-[:E]->(x)",
    );
    let cyc = conn
        .query("MATCH (x:C {id: 0}) RETURN count { (x)-[:E]->+(t) } AS trails")
        .unwrap();
    assert_eq!(cyc.rows, vec![vec![Value::Int(3)]]);
}

#[test]
fn cyclic_count_subquery_distinct_stays_pair_bounded() {
    let mut conn = k16_connection();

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
}

#[test]
fn cyclic_unbounded_trail_explosion_refuses_with_walk_budget_exceeded() {
    let mut conn = k16_connection();

    // Bare QPP trail count.
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) } AS n",
        "WalkBudgetExceeded",
    );

    // Legacy `*` variable-length trail count (`pattern_walk::walk_var_length`).
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R*]->(c) } AS n",
        "WalkBudgetExceeded",
    );

    // Zero-row emitting variant (`WHERE c.id < 0`, a runtime-false predicate
    // that cannot be constant-folded away) proves refusal comes from the
    // edge-visit walk budget rather than an output-row memory limit.
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) WHERE c.id < 0 } AS n",
        "WalkBudgetExceeded",
    );
}
