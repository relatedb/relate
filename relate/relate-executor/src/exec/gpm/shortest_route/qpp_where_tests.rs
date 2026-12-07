use std::collections::BTreeMap;

use relate_core::Value;

use crate::exec::test_support::{exec_autocommit, try_exec_cypher};
use crate::graph::Graph;

use super::anchor::AnchorArm;
use super::fan_drivers::{take_batches, without_batched_fan};
use super::fixtures::{
    guard_accepts, parity, parity_params, rich_mixed_graph, run, sorted, DirectionExt,
    InnerPlanKind, DIRS,
};

#[test]
fn qpp_where_head_tail_compile_to_bytecode_and_rel_uses_admission() {
    let g = rich_mixed_graph();

    let bytecode_cases = [
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE x.active = true)+ (b {id: 5}) \
         RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE y.age > 20)+ (b {id: 5}) \
         RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 1 (a {id: 0}) \
         ((x:X WHERE x.id >= 0)-[r:A|B]->(y:Y WHERE y.age >= 15) WHERE x.active = true AND y.age > 20)+ \
         (b {id: 5}) RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 1 (a {id: 0}) \
         ((x)-[r:A|B]->(y) WHERE (y.age > 20 OR y.active = true) AND NOT (y.id = 4))+ \
         (b {id: 5}) RETURN [n IN nodes(p) | n.id]",
    ];
    for q in bytecode_cases {
        let counts = parity(&g, q);
        assert!(
            counts.qpp_plans.contains(&InnerPlanKind::Bytecode),
            "expected Bytecode plan for {q}, got {:?}",
            counts.qpp_plans
        );
        assert!(
            !counts.qpp_plans.contains(&InnerPlanKind::Fallback),
            "unexpected Fallback plan for {q}, got {:?}",
            counts.qpp_plans
        );
    }

    let q_param =
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE y.age > $min_age)+ (b {id: 5}) \
                   RETURN [n IN nodes(p) | n.id]";
    let params = BTreeMap::from([("min_age".to_string(), Value::Int(20))]);
    let counts = parity_params(&g, q_param, &params);
    assert!(counts.qpp_plans.contains(&InnerPlanKind::Bytecode));
    assert!(!counts.qpp_plans.contains(&InnerPlanKind::Fallback));

    let q_fallback = "MATCH (ref {id: 1}) \
                      MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE y.age > ref.age)+ (b {id: 5}) \
                      RETURN [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_fallback);
    assert!(counts.qpp_plans.contains(&InnerPlanKind::Fallback));

    let q_rel = "MATCH p = ALL SHORTEST (a {id: 0}) ((x)-[r:A|B]->(y) WHERE r.w >= 4 AND r.w <= 11)+ (b {id: 5}) \
                 RETURN [n IN nodes(p) | n.id], [e IN r | e.w]";
    let counts = parity(&g, q_rel);
    assert!(counts.route_runs > 0);
    assert!(
        counts
            .qpp_plans
            .iter()
            .all(|k| *k == InnerPlanKind::LabelsOnly),
        "rel-only QPP WHERE should keep LabelsOnly nodes, got {:?}",
        counts.qpp_plans
    );
}

#[test]
fn qpp_where_selectors_directions_bounds_and_cross_element_parity() {
    let g = rich_mixed_graph();
    let selectors = [
        "SHORTEST 1",
        "ANY SHORTEST",
        "ALL SHORTEST",
        "SHORTEST 2",
        "SHORTEST 2 GROUPS",
        "ANY 2",
    ];
    let predicates = [
        "x.age < y.age",
        "x.active = true OR y.active = true",
        "NOT (x.age > y.age)",
        "x.age + y.age >= $sum",
        "r.w >= 4 AND x.id <> y.id",
        "x.active = true AND y.age > 15 AND r.w >= 2 AND x.id <> y.id AND $ok = true",
        "x.age < y.age OR y.age IS NULL",
    ];
    let params = BTreeMap::from([
        ("sum".to_string(), Value::Int(35)),
        ("ok".to_string(), Value::Bool(true)),
    ]);

    for sel in selectors {
        for dir in DIRS {
            let (l, r) = dir.arrows();
            for quant in ["{0,4}", "{1,4}"] {
                for pred in predicates {
                    let q = format!(
                        "MATCH p = {sel} (a {{id: 0}}) ((x){l}[r:A|B]{r}(y) WHERE {pred}){quant} (b {{id: 5}}) \
                         RETURN [n IN nodes(p) | n.id], [e IN r | e.w]"
                    );
                    parity_params(&g, &q, &params);
                }
            }
        }
    }
}

#[test]
fn qpp_where_three_valued_null_semantics() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (n0:N {id: 0, v: 10}),
                (n1:N {id: 1}),
                (n2:N {id: 2, v: 20}),
                (n3:N {id: 3, v: 30}),
                (n0)-[:R {w: 5}]->(n1)-[:R {w: 5}]->(n3),
                (n0)-[:R {w: 5}]->(n2)-[:R {w: 5}]->(n3),
                (n0)-[:R]->(n3)",
    )
    .unwrap();

    for q in [
        "MATCH p = ALL SHORTEST (a:N {id: 0}) ((x)-[r:R]->(y) WHERE x.v < y.v)+ (b:N {id: 3}) \
         RETURN [n IN nodes(p) | n.id]",
        "MATCH p = ALL SHORTEST (a:N {id: 0}) ((x)-[r:R]->(y) WHERE NOT (x.v > y.v))+ (b:N {id: 3}) \
         RETURN [n IN nodes(p) | n.id]",
        "MATCH p = ALL SHORTEST (a:N {id: 0}) ((x)-[r:R]->(y) WHERE x.v IS NULL OR y.v > 15)+ (b:N {id: 3}) \
         RETURN [n IN nodes(p) | n.id]",
        "MATCH p = ALL SHORTEST (a:N {id: 0}) ((x)-[r:R]->(y) WHERE r.w > 0 AND x.v < y.v)+ (b:N {id: 3}) \
         RETURN [n IN nodes(p) | n.id]",
    ] {
        parity(&g, q);
    }
}

#[test]
fn qpp_where_lazy_const_error_suppression_and_propagation() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (iso:Solo {id: 0}),
                (a:Good {id: 1}),
                (bad:Bad {id: 2}),
                (b:Good {id: 3}),
                (c:Good {id: 4}),
                (a)-[:R]->(bad),
                (c)-[:R]->(c)",
    )
    .unwrap();

    let min0_self = "MATCH p = SHORTEST 1 (a:Solo {id: 0}) ((x)-[r:R]->(y) WHERE 1/0 = 1){0,3} (b:Solo {id: 0}) \
                     RETURN length(p)";
    parity(&g, min0_self);

    let isolated_l1 =
        "MATCH p = SHORTEST 1 (a:Solo {id: 0}) ((x)-[r:R]->(y) WHERE 1/0 = 1)+ (b:Solo {id: 0}) \
                       RETURN length(p)";
    parity(&g, isolated_l1);

    let bad_tail_pair = "MATCH p = SHORTEST 1 (a:Good {id: 1}) ((x:Good)-[r:R]->(y:Good) WHERE 1/0 = 1)+ (b:Good {id: 3}) \
                         RETURN length(p)";
    parity(&g, bad_tail_pair);

    let bad_tail_fan =
        "MATCH p = SHORTEST 1 (a:Good {id: 1}) ((x:Good)-[r:R]->(y:Good) WHERE 1/0 = 1)+ (b) \
                        RETURN length(p)";
    parity(&g, bad_tail_fan);

    let active_hop = "MATCH p = SHORTEST 1 (a:Good {id: 4}) ((x:Good)-[r:R]->(y:Good) WHERE 1/0 = 1)+ (b:Good {id: 4}) \
                      RETURN length(p)";
    assert!(try_exec_cypher(&g, active_hop).is_err());
    parity(&g, active_hop);
}

#[test]
fn qpp_where_anchors_pair_fan_forward_backward_sweep_and_loop() {
    let g = rich_mixed_graph();

    let q_pair =
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE x.id < y.id)+ (b {id: 5}) \
                  RETURN a.id, b.id, [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_pair);
    assert_eq!(counts.arms, vec![AnchorArm::Pair]);

    let q_fan_fwd = "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE x.id < y.id)+ (b) \
                     RETURN a.id, b.id, [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_fan_fwd);
    assert_eq!(counts.arms, vec![AnchorArm::FanForward]);

    let q_fan_bwd = "MATCH p = SHORTEST 1 (a) ((x)-[r:A|B]->(y) WHERE x.id < y.id)+ (b {id: 5}) \
                     RETURN a.id, b.id, [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_fan_bwd);
    assert_eq!(counts.arms, vec![AnchorArm::FanBackward]);

    let q_loop = "MATCH p = SHORTEST 1 (a) ((x)-[r:A|B]-(y) WHERE x.id <> y.id)+ (a) \
                  RETURN a.id, length(p), [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_loop);
    assert_eq!(counts.arms, vec![AnchorArm::Loop]);

    for sel in [
        "SHORTEST 1",
        "ALL SHORTEST",
        "SHORTEST 2",
        "SHORTEST 2 GROUPS",
    ] {
        for dir in DIRS {
            let (l, r) = dir.arrows();
            for quant in ["{0,3}", "{1,3}"] {
                for (lhs, rhs) in [
                    ("(a {id: 0})", "(b)"),
                    ("(a)", "(b {id: 5})"),
                    ("(a)", "(a)"),
                ] {
                    let q = format!(
                        "MATCH p = {sel} {lhs} ((x:X|Y){l}[r:A|B]{r}(y) WHERE x.id <> y.id AND r.w >= 2){quant} {rhs} \
                         RETURN a.id, length(p), [n IN nodes(p) | n.id]"
                    );
                    parity(&g, &q);
                }
            }
        }
    }
}

#[test]
fn qpp_fan_origin_rejection_skips_expansion_and_preserves_min0_self_pair() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (s:Start {id: 0, ok: false}),
                (m1:Mid {id: 1, ok: true}),
                (m2:Mid {id: 2, ok: true}),
                (e:End {id: 3, ok: false}),
                (s)-[:R]->(m1)-[:R]->(m2)-[:R]->(e)",
    )
    .unwrap();

    let fwd_min1 = "MATCH p = SHORTEST 1 (a:Start {id: 0}) ((x WHERE x.ok = true)-[:R]->(y))+ (b) \
                    RETURN a.id, b.id, length(p)";
    let (rows, counts) = run(&g, fwd_min1);
    assert!(rows.is_empty());
    assert_eq!(counts.arms, vec![AnchorArm::FanForward]);
    assert_eq!(counts.expands, 0, "rejected forward origin must not expand");
    parity(&g, fwd_min1);

    let fwd_min0 =
        "MATCH p = SHORTEST 1 (a:Start {id: 0}) ((x WHERE x.ok = true)-[:R]->(y)){0,3} (b) \
                    RETURN a.id, b.id, length(p)";
    let (rows, counts) = run(&g, fwd_min0);
    assert_eq!(
        rows,
        vec![vec![Value::Int(0), Value::Int(0), Value::Int(0)]]
    );
    assert_eq!(counts.arms, vec![AnchorArm::FanForward]);
    assert_eq!(counts.expands, 0, "min=0 self-pair without L>=1 expansion");
    parity(&g, fwd_min0);

    let bwd_min1 = "MATCH p = SHORTEST 1 (a) ((x)-[:R]->(y WHERE y.ok = true))+ (b:End {id: 3}) \
                    RETURN a.id, b.id, length(p)";
    let (rows, counts) = run(&g, bwd_min1);
    assert!(rows.is_empty());
    assert_eq!(counts.arms, vec![AnchorArm::FanBackward]);
    assert_eq!(
        counts.expands, 0,
        "rejected backward origin must not expand"
    );
    parity(&g, bwd_min1);

    let bwd_min0 =
        "MATCH p = SHORTEST 1 (a) ((x)-[:R]->(y WHERE y.ok = true)){0,3} (b:End {id: 3}) \
                    RETURN a.id, b.id, length(p)";
    let (rows, counts) = run(&g, bwd_min0);
    assert_eq!(
        rows,
        vec![vec![Value::Int(3), Value::Int(3), Value::Int(0)]]
    );
    assert_eq!(counts.arms, vec![AnchorArm::FanBackward]);
    assert_eq!(counts.expands, 0, "min=0 self-pair without L>=1 expansion");
    parity(&g, bwd_min0);
}

#[test]
fn qpp_where_batched_sweep_matches_layered_and_gpm() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(0, 19) AS i
         CREATE (:N {id: i, ok: i % 3 <> 1, grp: CASE WHEN i < 4 THEN 0 ELSE 1 END})",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "MATCH (a:N), (b:N)
         WHERE b.id = (a.id + 1) % 20 OR b.id = (a.id + 3) % 20
         CREATE (a)-[:R {w: (a.id + b.id) % 7}]->(b)",
    )
    .unwrap();

    for q in [
        "MATCH p = ALL SHORTEST (a:N {grp: 0}) ((x)-[r:R]->(y) WHERE x.ok = true AND x.id < y.id){1,4} (b:N) \
         RETURN a.id, b.id, [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 1 (a:N {grp: 0}) ((x)-[r:R]->(y) WHERE x.ok = true AND r.w >= 2){0,4} (b:N) \
         RETURN a.id, b.id, [n IN nodes(p) | n.id]",
        "MATCH p = ALL SHORTEST (a:N) ((x)-[r:R]->(y) WHERE y.ok = true AND x.id < y.id){1,4} (b:N {grp: 0}) \
         RETURN a.id, b.id, [n IN nodes(p) | n.id]",
    ] {
        let _ = take_batches();
        let (batched, _) = run(&g, q);
        let batches = take_batches();
        assert!(batches > 0, "expected Sweep batches for {q}");
        let (layered, _) = without_batched_fan(|| run(&g, q));
        assert_eq!(sorted(batched), sorted(layered), "sweep vs layered for {q}");
        parity(&g, q);
    }
}

#[test]
fn qpp_where_row_varying_predicates_do_not_poison_reach_cache() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (s:S {id: 0, v: 5}),
                (m0:M {id: 1, v: 10}),
                (m1:M {id: 2, v: 20}),
                (t0:T {id: 3, v: 15}),
                (t1:T {id: 4, v: 25}),
                (c0:Cut {min_v: 18, min_sum: 35, allow: false}),
                (c1:Cut {min_v: 5, min_sum: 10, allow: true}),
                (s)-[:R {w: 1}]->(m0)-[:R {w: 1}]->(t0),
                (s)-[:R {w: 2}]->(m1)-[:R {w: 2}]->(t1)",
    )
    .unwrap();

    for q in [
        "MATCH (a:S), (b:T), (c:Cut) \
         MATCH p = SHORTEST 1 (a) ((x)-[r:R]->(y) WHERE y.v > c.min_v)+ (b) \
         RETURN b.id, c.min_v, length(p)",
        "MATCH (a:S), (b:T), (c:Cut) \
         MATCH p = SHORTEST 1 (a) ((x)-[r:R]->(y) WHERE x.v + y.v > c.min_sum)+ (b) \
         RETURN b.id, c.min_sum, length(p)",
        "MATCH (a:S), (b:T), (c:Cut) \
         MATCH p = SHORTEST 1 (a) ((x)-[r:R]->(y) WHERE c.allow = true)+ (b) \
         RETURN b.id, c.allow, length(p)",
    ] {
        parity(&g, q);
    }
}

#[test]
fn qpp_where_unbound_outer_var_declines_to_gpm() {
    let g = rich_mixed_graph();
    let q_start_var =
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE y.age > a.age)+ (b {id: 5}) \
                       RETURN [n IN nodes(p) | n.id]";
    assert!(!guard_accepts(q_start_var));
    let (rows, counts) = run(&g, q_start_var);
    assert_eq!(counts.route_runs, 0);
    assert!(!rows.is_empty());

    let q_end_var =
        "MATCH p = SHORTEST 1 (a {id: 0}) ((x)-[r:A|B]->(y) WHERE x.age < b.age)+ (b {id: 5}) \
                     RETURN [n IN nodes(p) | n.id]";
    assert!(!guard_accepts(q_end_var));
    let (rows, counts) = run(&g, q_end_var);
    assert_eq!(counts.route_runs, 0);
    assert!(!rows.is_empty());
}

#[test]
fn cyclic_wiki_graph_qpp_where_expansions_stay_bounded() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(0, 30) AS i
         CREATE (:Page {id: i, slug: CASE WHEN i = 0 THEN 'home' ELSE 'p' + toString(i) END,
                        published: i % 5 <> 4, rank: i})",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "MATCH (a:Page), (b:Page)
         WHERE b.id = (a.id + 1) % 31
            OR b.id = (a.id + 2) % 31
            OR b.id = (a.id + 7) % 31
         CREATE (a)-[:LINKS {weight: (a.id + b.id) % 10}]->(b)",
    )
    .unwrap();

    for q in [
        "MATCH p = SHORTEST 1 (a:Page {slug: 'home'}) \
         ((x:Page)-[r:LINKS]-(y:Page) WHERE x.published = true AND y.published = true)+ (b:Page) \
         RETURN b.slug, length(p)",
        "MATCH p = SHORTEST 1 (a:Page {slug: 'home'}) \
         ((x:Page)-[r:LINKS]-(y:Page) WHERE x.rank <> y.rank AND r.weight >= 2)+ (b:Page) \
         RETURN b.slug, length(p)",
        "MATCH p = ALL SHORTEST (a:Page {slug: 'home'}) \
         ((x:Page)-[r:LINKS]->(y:Page) WHERE x.published = true AND x.rank < y.rank)+ (b:Page {slug: 'p28'}) \
         RETURN length(p)",
    ] {
        let (rows, counts) = run(&g, q);
        assert!(counts.route_runs > 0, "must take shortest_route: {q}");
        assert!(!rows.is_empty(), "expected matches on wiki graph: {q}");
        assert!(
            counts.expands < 20_000,
            "expected polynomial bounded expansions on 31-node cyclic wiki, got {} for {q}",
            counts.expands
        );
    }
}

fn lollipop(clique: usize) -> Graph {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!("UNWIND range(0, {clique}) AS i CREATE (:N {{id: i, ok: true}})"),
    )
    .unwrap();
    exec_autocommit(
        &g,
        "MATCH (a:N), (b:N)
         WHERE (a.id = 0 AND b.id = 1) OR (a.id >= 1 AND b.id > a.id)
         CREATE (a)-[:R {w: a.id + b.id}]->(b)",
    )
    .unwrap();
    g
}

fn lollipop_queries() -> Vec<(String, AnchorArm)> {
    let mut out = Vec::new();
    for sel in [
        "SHORTEST 1",
        "ANY SHORTEST",
        "ALL SHORTEST",
        "SHORTEST 3",
        "SHORTEST 2 GROUPS",
    ] {
        for quant in ["+", "{0,}"] {
            for (anchors, arm) in [
                (
                    "(a {id: 0}) ((x)-[r:R]-(y) WHERE x.ok = true AND r.w > 0)Q (b {id: 0})",
                    AnchorArm::Pair,
                ),
                (
                    "(a {id: 1}) ((x)-[r:R]-(y) WHERE x.ok = true AND r.w > 0)Q (b {id: 1})",
                    AnchorArm::Pair,
                ),
                (
                    "(a {id: 0}) ((x)-[r:R]-(y) WHERE x.id <> y.id)Q (b)",
                    AnchorArm::FanForward,
                ),
                (
                    "(a) ((x)-[r:R]-(y) WHERE x.id <> y.id)Q (b {id: 0})",
                    AnchorArm::FanBackward,
                ),
                (
                    "(a) ((x)-[r:R]-(y) WHERE x.ok = true)Q (a)",
                    AnchorArm::Loop,
                ),
            ] {
                let q = format!(
                    "MATCH p = {sel} {} RETURN a.id, [n IN nodes(p) | n.id], length(p)",
                    anchors.replace(")Q ", &format!("){quant} "))
                );
                out.push((q, arm));
            }
        }
    }
    out
}

#[test]
fn lollipop_stem_self_pair_has_no_closed_trail_on_a_dense_cycle() {
    let g = lollipop(7);
    for (q, arm) in lollipop_queries() {
        let (rows, counts) = run(&g, &q);
        assert_eq!(counts.arms, vec![arm], "{q}");
        assert!(
            counts.expands < 5_000,
            "got {} expands for {q}",
            counts.expands
        );
        let stem_closed = rows.iter().any(|row| {
            row[0] == Value::Int(0)
                && row[2] != Value::Int(0)
                && matches!(&row[1], Value::List(ns) if ns.last() == Some(&Value::Int(0)))
        });
        assert!(!stem_closed, "the stem closes no trail: {q} -> {rows:?}");
    }
}

#[test]
fn lollipop_self_pairs_match_the_walker() {
    let g = lollipop(5);
    for (q, arm) in lollipop_queries() {
        assert_eq!(parity(&g, &q).arms, vec![arm], "{q}");
    }
}
