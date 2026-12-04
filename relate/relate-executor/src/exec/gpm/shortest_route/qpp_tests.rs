//! Conformance and parity tests for 1-hop quantified path pattern (QPP) interior
//! node predicates routed through `shortest_route`.

use std::collections::BTreeMap;

use relate_core::Value;

use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;

use super::fixtures::{gpm, parity, parity_params, run, sorted, InnerPlanKind};

#[test]
fn one_hop_qpp_interior_predicates_bytecode_and_fallback() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:User {id: 1, age: 30, active: true, blocked: false, min_age: 18}),
                (b:User {id: 2, age: 15, active: true, blocked: true, min_age: 20}),
                (c:User {id: 3, age: 25, active: false, blocked: false, min_age: 18}),
                (d:User {id: 4, age: 40, active: true, blocked: false, min_age: 20}),
                (e:User {id: 5, age: 10, active: false, blocked: false, min_age: 5}),
                (a)-[:FOLLOWS]->(b)-[:FOLLOWS]->(d),
                (a)-[:FOLLOWS]->(c)-[:FOLLOWS]->(d),
                (a)-[:FOLLOWS]->(e)-[:FOLLOWS]->(c)",
    )
    .unwrap();

    // Parameter-free query perturbations driven from a compact table:
    // 1. Simple comparison (bytecode)
    // 2. Boolean OR + NOT (bytecode)
    // 3. Mirrored literal (bytecode)
    // 4. Two-property comparison on same node (bytecode)
    // 5. Outer-row variable reference (declines bytecode, engages clean fallback parity)
    let cases = [
        (
            "simple comparison",
            "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[:FOLLOWS]->(m:User WHERE m.age > 20)){1,5} (b:User {id: 4}) \
             RETURN [n IN nodes(p) | n.id]",
            InnerPlanKind::Bytecode,
        ),
        (
            "boolean OR + NOT",
            "MATCH p = SHORTEST 1 (a:User {id: 1}) \
             ((u:User)-[:FOLLOWS]->(m:User WHERE (m.age > 20 OR m.active = true) AND NOT (m.blocked = true))){1,5} (b:User {id: 4}) \
             RETURN [n IN nodes(p) | n.id]",
            InnerPlanKind::Bytecode,
        ),
        (
            "mirrored literal",
            "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[:FOLLOWS]->(m:User WHERE 20 < m.age)){1,5} (b:User {id: 4}) \
             RETURN [n IN nodes(p) | n.id]",
            InnerPlanKind::Bytecode,
        ),
        (
            "two-property comparison",
            "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[:FOLLOWS]->(m:User WHERE m.age > m.min_age)){1,5} (b:User {id: 4}) \
             RETURN [n IN nodes(p) | n.id]",
            InnerPlanKind::Bytecode,
        ),
        (
            "outer-row variable reference fallback",
            "MATCH (a:User {id: 2}) \
             MATCH p = SHORTEST 1 (start:User {id: 1}) ((u:User)-[:FOLLOWS]->(m:User WHERE m.age > a.age)){1,5} (b:User {id: 4}) \
             RETURN [n IN nodes(p) | n.id]",
            InnerPlanKind::Fallback,
        ),
    ];

    for (label, q, expected_kind) in cases {
        let counts = parity(&g, q);
        assert!(counts.route_runs > 0, "{label} must engage route: {q}");
        assert!(
            counts.qpp_plans.contains(&expected_kind),
            "{label} must prepare {expected_kind:?}, got {:?}",
            counts.qpp_plans
        );
        let unexpected = match expected_kind {
            InnerPlanKind::Bytecode => InnerPlanKind::Fallback,
            InnerPlanKind::Fallback => InnerPlanKind::Bytecode,
            InnerPlanKind::LabelsOnly => InnerPlanKind::Fallback,
        };
        assert!(
            !counts.qpp_plans.contains(&unexpected),
            "{label} must not prepare {unexpected:?}"
        );
    }

    // Parameterized constant: m.age > $min_age (evaluates param once in bytecode prepare)
    let q_param = "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[:FOLLOWS]->(m:User WHERE m.age > $min_age)){1,5} (b:User {id: 4}) \
                   RETURN [n IN nodes(p) | n.id]";
    let mut params = BTreeMap::new();
    params.insert("min_age".to_string(), Value::Int(20));
    let counts = parity_params(&g, q_param, &params);
    assert!(
        counts.route_runs > 0,
        "parameterized constant must engage route: {q_param}"
    );
    assert!(
        counts.qpp_plans.contains(&InnerPlanKind::Bytecode),
        "parameterized query must prepare bytecode: {q_param}"
    );
    assert!(
        !counts.qpp_plans.contains(&InnerPlanKind::Fallback),
        "parameterized query must not prepare fallback: {q_param}"
    );
}

#[test]
fn qpp_level_where_and_rel_where_bytecode_and_edge_filter_parity() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (n1:User {id: 1, age: 10, active: true}),
                (n2:User {id: 2, age: 25, active: true}),
                (n3:User {id: 3, age: 15, active: false}),
                (n4:User {id: 4, age: 30, active: true}),
                (n5:User {id: 5, age: 40, active: true}),
                (n1)-[:E {weight: 3}]->(n2),
                (n1)-[:E {weight: 8}]->(n3),
                (n2)-[:E {weight: 7}]->(n4),
                (n3)-[:E {weight: 9}]->(n4),
                (n4)-[:E {weight: 10}]->(n5),
                (n1)-[:E {weight: 12}]->(n4),
                (n2)-[:E {weight: 2}]->(n5),
                (n5)-[:E {weight: 6}]->(n1)",
    )
    .unwrap();

    // 1. QPP-level WHERE reading only tail -> promoted to NodeBytecode on tail.
    let q_tail = "MATCH p = ALL SHORTEST (a:User {id: 1}) ((u:User)-[:E]->(v:User) WHERE v.age > 20){1,4} (b:User {id: 5}) \
                  RETURN [n IN nodes(p) | n.id]";
    let counts = parity(&g, q_tail);
    assert!(counts.route_runs > 0, "tail QPP WHERE must engage route");
    assert_eq!(
        counts.qpp_plans,
        vec![InnerPlanKind::LabelsOnly, InnerPlanKind::Bytecode],
        "tail QPP WHERE must compile to bytecode"
    );

    // 2. QPP-level WHERE reading head AND tail in separate conjuncts -> Bytecode on both.
    let q_both = "MATCH p = ALL SHORTEST (a:User {id: 1}) ((u:User)-[:E]->(v:User) WHERE u.active = true AND v.age > $min){1,4} (b:User {id: 5}) \
                  RETURN [n IN nodes(p) | n.id]";
    let mut params = BTreeMap::new();
    params.insert("min".to_string(), Value::Int(20));
    let counts = parity_params(&g, q_both, &params);
    assert!(
        counts.route_runs > 0,
        "both-node QPP WHERE must engage route"
    );
    assert_eq!(
        counts.qpp_plans,
        vec![InnerPlanKind::Bytecode, InnerPlanKind::Bytecode],
        "head and tail QPP WHERE conjuncts must both compile to bytecode"
    );

    // 3. Edge-level QPP WHERE (rel property & cross-endpoint comparison) across
    //    Out / In / Both, SHORTEST 1 / ALL SHORTEST / SHORTEST 2 / SHORTEST 2 GROUPS,
    //    and Pair / FanForward / FanBackward / Loop anchors.
    for q in [
        // Outgoing
        "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE r.weight > 5){1,4} (b:User {id: 5}) RETURN length(p)",
        "MATCH p = ALL SHORTEST (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE r.weight > 5){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 2 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE r.weight > 5){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 2 GROUPS (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE u.age < v.age){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        // Incoming
        "MATCH p = SHORTEST 1 (a:User {id: 5}) ((u:User)<-[r:E]-(v:User) WHERE r.weight > 5 AND u.age > v.age){1,4} (b:User {id: 1}) RETURN length(p)",
        "MATCH p = ALL SHORTEST (a:User {id: 5}) ((u:User)<-[r:E]-(v:User) WHERE u.age > v.age){1,4} (b:User {id: 1}) RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 2 (a:User {id: 5}) ((u:User)<-[r:E]-(v:User) WHERE u.age > v.age){1,4} (b:User {id: 1}) RETURN [n IN nodes(p) | n.id]",
        // Undirected (Both)
        "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[r:E]-(v:User) WHERE u.age < v.age){1,4} (b:User {id: 5}) RETURN length(p)",
        "MATCH p = ALL SHORTEST (a:User {id: 1}) ((u:User)-[r:E]-(v:User) WHERE u.age < v.age){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 2 (a:User {id: 1}) ((u:User)-[r:E]-(v:User) WHERE u.age < v.age){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        // Inner relationship inline WHERE with anonymous inner nodes
        "MATCH p = ALL SHORTEST (a:User {id: 1}) (()-[r:E WHERE r.weight > 5]->()){1,4} (b:User {id: 5}) RETURN [n IN nodes(p) | n.id]",
        // FanForward & FanBackward with QPP interior + edge predicates
        "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE u.active = true AND r.weight > 5){1,4} (b:User) RETURN b.id, length(p)",
        "MATCH p = ALL SHORTEST (a:User) ((u:User)-[r:E]->(v:User) WHERE u.age < v.age){1,4} (b:User {id: 5}) RETURN a.id, [n IN nodes(p) | n.id]",
        "MATCH p = SHORTEST 2 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE v.age > 20){1,4} (b:User) RETURN b.id, [n IN nodes(p) | n.id]",
        // Same-variable Loop anchor with QPP predicates
        "MATCH p = SHORTEST 1 (a:User) ((u:User)-[r:E]->(v:User) WHERE r.weight > 5){1,4} (a) RETURN a.id, length(p)",
        "MATCH p = SHORTEST 2 (a:User) ((u:User)-[r:E]->(v:User) WHERE r.weight > 5){1,4} (a) RETURN a.id, [n IN nodes(p) | n.id]",
    ] {
        let counts = parity(&g, q);
        assert!(counts.route_runs > 0, "must engage route: {q}");
    }
}

#[test]
fn qpp_zero_min_emits_zero_length_even_when_qpp_where_fails() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:User {id: 1, age: 10}), (b:User {id: 2, age: 50}), (a)-[:E {w: 1}]->(b)-[:E {w: 1}]->(a)",
    )
    .unwrap();

    for q in [
        "MATCH p = SHORTEST 1 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE u.age > 100){0,3} (b:User {id: 1}) RETURN length(p)",
        "MATCH p = ALL SHORTEST (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE r.w > 100){0,3} (b:User {id: 1}) RETURN length(p)",
        "MATCH p = SHORTEST 2 (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE u.age > 100){0,3} (b:User {id: 1}) RETURN length(p)",
        "MATCH p = SHORTEST 2 GROUPS (a:User {id: 1}) ((u:User)-[r:E]->(v:User) WHERE false){0,3} (b:User {id: 1}) RETURN length(p)",
        "MATCH p = SHORTEST 2 (a:User) ((u:User)-[r:E]->(v:User) WHERE u.age > 100){0,3} (a) RETURN a.id, length(p)",
    ] {
        let counts = parity(&g, q);
        assert!(counts.route_runs > 0, "must engage route: {q}");
    }
}

#[test]
fn outer_row_variable_in_qpp_where_does_not_poison_reach_cache() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (s:N {id: 0}), (m:N {id: 1}), (t:N {id: 2}),
                (s)-[:E {w: 5}]->(m)-[:E {w: 5}]->(t)",
    )
    .unwrap();

    // First two rows from the same `s` use `thresh = 10` (unreachable), which
    // would populate ReachCache with an empty reach set if not skipped for
    // row-dependent QPP predicates; the third row uses `thresh = 1` (reachable).
    let q = "UNWIND [10, 10, 1] AS thresh \
             MATCH (s:N {id: 0}), (t:N {id: 2}) \
             OPTIONAL MATCH p = SHORTEST 1 (s) ((u)-[r:E]->(v) WHERE r.w > thresh){1,3} (t) \
             RETURN thresh, CASE WHEN p IS NULL THEN -1 ELSE length(p) END AS len";
    let counts = parity(&g, q);
    assert!(counts.route_runs > 0, "must engage route: {q}");
}

#[test]
fn deferred_qpp_predicate_referencing_later_variable_declines_to_gpm() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:N {id: 1, v: 10}), (b:N {id: 2, v: 20}), (c:N {id: 3, v: 30}),
                (a)-[:E]->(b)-[:E]->(c)",
    )
    .unwrap();

    // `c` is declared after the QPP in the same path pattern, so
    // `path_defers_qpp_predicates` declines this pattern cleanly to GPM.
    let q =
        "MATCH p = SHORTEST 1 (a:N {id: 1}) ((u)-[:E]->(v) WHERE v.v <= c.v){1,3} (c:N {id: 3}) \
             RETURN [n IN nodes(p) | n.id]";
    let (rows, counts) = run(&g, q);
    assert_eq!(
        counts.route_runs, 0,
        "deferred QPP predicate must decline to GPM: {q}"
    );
    assert_eq!(sorted(rows), gpm(&g, q), "{q}");
}

#[test]
fn differential_matrix_wave5a_vs_gpm() {
    let g = Graph::default();
    // Rich graph with self-loops, 2-cycles, 3-cycles, parallel edges, multiple
    // rel types (:A, :B), labels (:X, :Y), and nullable properties.
    exec_autocommit(
        &g,
        "CREATE (n0:X {id: 0, age: 10, active: true}),
                (n1:X:Y {id: 1, age: 25, active: false}),
                (n2:Y {id: 2, age: 30, active: true}),
                (n3:X:Y {id: 3, active: true}),
                (n4:X {id: 4, age: 15, active: false}),
                (n5:Y {id: 5, age: 40, active: true}),
                (n0)-[:A {w: 5}]->(n0),
                (n0)-[:B {w: 1}]->(n1),
                (n0)-[:A {w: 8}]->(n1),
                (n1)-[:A {w: 6}]->(n0),
                (n1)-[:B {w: 9}]->(n2),
                (n2)-[:A {w: 4}]->(n3),
                (n3)-[:B {w: 7}]->(n0),
                (n0)-[:A {w: 2}]->(n4),
                (n4)-[:A {w: 10}]->(n5),
                (n2)-[:A {w: 11}]->(n5),
                (n5)-[:B {w: 3}]->(n2),
                (n3)-[:A {w: 6}]->(n5)",
    )
    .unwrap();

    // 1. Unified selectors x anchors x directions x bounds (var-length)
    let selectors = [
        ("ANY", false),
        ("ANY 1", false),
        ("ANY 2", true),
        ("SHORTEST 1", false),
        ("SHORTEST GROUP", true),
        ("SHORTEST 2", true),
        ("SHORTEST 2 GROUPS", true),
    ];
    let endpoints = [
        ("(a {id: 0})", "(b {id: 5})"),
        ("(a {id: 0})", "(b {id: 0})"),
        ("(a {id: 0})", "(b)"),
        ("(a)", "(b {id: 5})"),
        ("(a:X)", "(b:Y)"),
        ("(a)", "(b)"),
        ("(a)", "(a)"),
        ("(a:X)", "(a:X)"),
    ];
    let rels = [
        "-[:A|B*0..3]->",
        "-[:A|B*1..3]->",
        "<-[:A|B*0..3]-",
        "<-[:A|B*1..3]-",
        "-[:A|B*0..3]-",
        "-[:A|B*1..3]-",
        "(()-[r:A|B WHERE r.w > 4]->()){1,3}",
    ];
    for (sel, exact_nodes) in selectors {
        let ret = if exact_nodes {
            "a.id, b.id, [n IN nodes(p) | n.id]"
        } else {
            "a.id, b.id, length(p)"
        };
        for (lhs, rhs) in endpoints {
            let ret_loop = if lhs == rhs {
                if exact_nodes {
                    "a.id, [n IN nodes(p) | n.id]"
                } else {
                    "a.id, length(p)"
                }
            } else {
                ret
            };
            for rel in rels {
                let q = format!("MATCH p = {sel} {lhs}{rel}{rhs} RETURN {ret_loop}");
                let (rows, counts) = run(&g, &q);
                assert!(counts.route_runs > 0, "expected route: {q}");
                assert_eq!(sorted(rows), gpm(&g, &q), "MISMATCH (var-len): {q}");
            }
        }
    }

    // 2. 1-hop QPP with qpp.where_clause x selectors x anchors x directions x bounds
    let qpp_wheres = [
        "v.age > 20",
        "u.active = true",
        "u.active = true AND v.age > 20",
        "u.age < v.age",
        "r.w > 5",
        "r.w > 5 AND u.age < v.age",
        "v.age IS NULL",
        "u.age > 20 OR v.age > 20",
        "NOT (u.active = false)",
        "false",
        "true",
    ];
    let qpp_dirs = [("->", "u:X", "v"), ("<-", "u", "v:Y"), ("-", "u", "v")];
    for (sel, exact_nodes) in [
        ("ANY", false),
        ("ANY 2", true),
        ("SHORTEST 1", false),
        ("SHORTEST GROUP", true),
        ("SHORTEST 2", true),
        ("SHORTEST 2 GROUPS", true),
    ] {
        for (lhs, rhs) in [
            ("(a {id: 0})", "(b {id: 5})"),
            ("(a {id: 0})", "(b {id: 0})"),
            ("(a {id: 0})", "(b)"),
            ("(a)", "(b {id: 5})"),
            ("(a:X)", "(b:Y)"),
            ("(a)", "(a)"),
        ] {
            let ret = if lhs == rhs {
                if exact_nodes {
                    "a.id, [n IN nodes(p) | n.id]"
                } else {
                    "a.id, length(p)"
                }
            } else if exact_nodes {
                "a.id, b.id, [n IN nodes(p) | n.id]"
            } else {
                "a.id, b.id, length(p)"
            };
            for (dir, u_pat, v_pat) in qpp_dirs {
                let edge = match dir {
                    "->" => format!("({u_pat})-[r:A|B]->({v_pat})"),
                    "<-" => format!("({u_pat})<-[r:A|B]-({v_pat})"),
                    _ => format!("({u_pat})-[r:A|B]-({v_pat})"),
                };
                for quant in ["{0,3}", "{1,3}"] {
                    for w in qpp_wheres {
                        let q = format!(
                            "MATCH p = {sel} {lhs} ({edge} WHERE {w}){quant} {rhs} RETURN {ret}"
                        );
                        let (rows, counts) = run(&g, &q);
                        assert!(counts.route_runs > 0, "expected route: {q}");
                        assert_eq!(sorted(rows), gpm(&g, &q), "MISMATCH (qpp): {q}");
                    }
                }
            }
        }
    }
}

#[test]
fn probe_batched_fan_walk_and_tiebreak_mismatches() {
    // 1. Batched fan (|X| * |Y| = 6 * 6 = 36 > SEEK_PAIR_LIMIT = 16) with SHORTEST 2 / GROUPS / ANY 2
    let g_batch = Graph::default();
    exec_autocommit(
        &g_batch,
        "CREATE (x0:X:Y {id: 0}), (x1:X {id: 1}), (x2:X {id: 2}), (x3:X {id: 3}), (x4:X {id: 4}), (x5:X {id: 5}),
                (y1:Y {id: 11}), (y2:Y {id: 12}), (y3:Y {id: 13}), (y4:Y {id: 14}), (y5:Y {id: 15}),
                (x0)-[:R]->(x0), (x0)-[:R]->(x1), (x1)-[:R]->(x0), (x0)-[:R]->(y1), (x1)-[:R]->(y1),
                (x1)-[:R]->(y2), (x2)-[:R]->(y2), (x2)-[:R]->(y3), (x3)-[:R]->(y3), (x3)-[:R]->(y4),
                (x4)-[:R]->(y4), (x4)-[:R]->(y5), (x5)-[:R]->(y5), (y1)-[:R]->(y2), (y2)-[:R]->(y3)",
    )
    .unwrap();
    for sel in [
        "ANY",
        "ANY 2",
        "SHORTEST GROUP",
        "SHORTEST 2",
        "SHORTEST 2 GROUPS",
    ] {
        for rel in ["-[:R*0..3]->", "-[:R*1..3]->", "-[:R*1..3]-"] {
            let ret = if sel == "ANY" {
                "a.id, b.id, length(p)"
            } else {
                "a.id, b.id, [n IN nodes(p) | n.id]"
            };
            let q = format!("MATCH p = {sel} (a:X){rel}(b:Y) RETURN {ret}");
            let (rows, counts) = run(&g_batch, &q);
            assert!(counts.route_runs > 0, "expected route: {q}");
            assert_eq!(
                sorted(rows),
                gpm(&g_batch, &q),
                "MISMATCH (batched fan): {q}"
            );
        }
    }

    // 2. Explicit WALK mode on closed paths
    let g_walk = Graph::default();
    exec_autocommit(&g_walk, "CREATE (a:N {id: 0})-[:R]->(b:N {id: 1})").unwrap();
    for q in [
        "MATCH p = ANY WALK (a:N)-[:R*1..3]-(a) RETURN a.id, length(p)",
        "MATCH p = ANY WALK (a:N {id: 0})-[:R*1..3]-(b:N {id: 0}) RETURN length(p)",
    ] {
        let (rows, counts) = run(&g_walk, q);
        assert_eq!(counts.route_runs, 0, "ANY WALK stays on GPM: {q}");
        assert_eq!(sorted(rows), gpm(&g_walk, q), "MISMATCH (walk): {q}");
    }

    // 3. Combined rel.properties / rel.where_clause + qpp.where_clause + node inline WHERE + group vars
    let g_combo = Graph::default();
    exec_autocommit(
        &g_combo,
        "CREATE (n0:X {id: 0, age: 10, active: true}),
                (n1:X {id: 1, age: 25, active: true}),
                (n2:X {id: 2, age: 30, active: false}),
                (n3:X {id: 3, age: 40, active: true}),
                (n0)-[:A {w: 5}]->(n1),
                (n1)-[:A {w: 5}]->(n3),
                (n0)-[:A {w: 9}]->(n2),
                (n2)-[:A {w: 9}]->(n3)",
    )
    .unwrap();
    for q in [
        "MATCH p = ALL SHORTEST (a:X {id: 0}) ((u:X WHERE u.active = true)-[r:A {w: 5}]->(v:X WHERE v.age > 15) WHERE u.age < v.age AND v.age < 50){1,3} (b:X {id: 3}) RETURN [x IN u | x.id], [x IN v | x.id], [x IN r | x.w]",
        "MATCH p = ALL SHORTEST (a:X {id: 0}) ((u:X WHERE u.active = true)-[r:A WHERE r.w >= 5]->(v:X) WHERE u.age < v.age){1,3} (b:X) RETURN b.id, [x IN u | x.id], [x IN v | x.id]",
        "MATCH (k:X {id: 0}) MATCH p = ALL SHORTEST (k) ((u:X WHERE u.age >= k.age)-[r:A]->(v:X) WHERE v.age > k.age AND u.age < v.age){1,3} (b:X) RETURN b.id, [x IN u | x.id], [x IN v | x.id]",
        "MATCH (k:X {id: 0}) MATCH p = SHORTEST 2 (k) ((u:X)-[r:A]->(v:X) WHERE v.age > k.age){0,3} (b:X) RETURN b.id, [x IN u | x.id], [x IN v | x.id]",
    ] {
        let (rows, counts) = run(&g_combo, q);
        assert!(counts.route_runs > 0, "expected route: {q}");
        assert_eq!(sorted(rows), gpm(&g_combo, q), "MISMATCH (combo): {q}");
    }
}
