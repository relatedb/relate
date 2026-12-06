//! Differential parity, PROFILE counter parity, cancellation, and uncommitted
//! write safety tests for Wave 6A parallel morsel-driven execution.

use std::collections::BTreeMap;

use relate_core::{with_query_threads, CancelToken, Error, Value};
use relate_front::parse_and_lower;
use relate_planner::plan;

use crate::exec::parallel_budget::with_min_parallel_work_units;
use crate::exec::test_support::{
    commit_scratch, exec_cypher, exec_write, profiled, write_scratch, Builder,
};
use crate::exec::{execute, ExecRequest};
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;
use crate::overlay::ExecGraph;

/// Build a 5,000-hub fixture covering `AllNodes`, `Ids`, `LabelUnion`
/// (`:Post|Comment`), 3-hop chains, cycles (`ExpandInto`), N-arm optional
/// stars, and 64-lane MS-BFS distinct folds.
fn parallel_fixture() -> Graph {
    let b = Builder::new();

    // Small target pools for star leaves and chain endpoints
    let tags: Vec<_> = (0..8)
        .map(|i| b.prop_node(&format!("t{i}"), &["Tag"], &[("id", Value::Int(i))]))
        .collect();
    let persons: Vec<_> = (0..12)
        .map(|i| b.prop_node(&format!("p{i}"), &["Person"], &[("id", Value::Int(i))]))
        .collect();
    let cities: Vec<_> = (0..6)
        .map(|i| b.prop_node(&format!("c{i}"), &["City"], &[("id", Value::Int(i))]))
        .collect();

    // 4,600 :Post / :Comment / :Post:Comment hubs (exceeds 4096 for Ids, AllNodes, LabelUnion)
    let mut hubs = Vec::with_capacity(4600);
    for i in 0..4600_i64 {
        let labels: &[&str] = match i % 5 {
            0 => &["Post", "Comment"], // overlap for LabelUnion dedup verification
            1 | 2 => &["Post"],
            _ => &["Comment"],
        };
        let n = b.prop_node(
            &format!("m{i}"),
            labels,
            &[("id", Value::Int(i)), ("score", Value::Int(i % 10))],
        );
        hubs.push(n);
    }

    // Wire star arms + chain edges
    for (idx, &m) in hubs.iter().enumerate() {
        let t = tags[idx % tags.len()];
        let p = persons[idx % persons.len()];
        b.rel(m, t, "HAS_TAG", &[]);
        b.rel(m, p, "HAS_CREATOR", &[]);
        if idx % 3 == 0 {
            let p2 = persons[(idx + 1) % persons.len()];
            b.rel(p2, m, "LIKES", &[]);
        }
        if idx % 4 == 0 {
            let t2 = tags[(idx + 3) % tags.len()];
            b.rel(m, t2, "HAS_TAG", &[]);
        }
    }
    for (idx, &p) in persons.iter().enumerate() {
        b.rel(p, cities[idx % cities.len()], "LOCATED_IN", &[]);
    }

    // Add triangles on a subset of hubs for cycle ExpandInto coverage
    for i in (0..600).step_by(3) {
        let a = hubs[i];
        let x = hubs[i + 1];
        let y = hubs[i + 2];
        b.rel(a, x, "LINK", &[]);
        b.rel(x, y, "LINK", &[]);
        b.rel(y, a, "LINK", &[]);
    }

    // Add 350 :Actor nodes with :KNOWS edges (>= 6 chunks of 64 lanes for parallel MS-BFS)
    let actors: Vec<_> = (0..350_i64)
        .map(|i| b.prop_node(&format!("a{i}"), &["Actor"], &[("id", Value::Int(i))]))
        .collect();
    for i in 0..actors.len() {
        b.rel(actors[i], actors[(i + 1) % actors.len()], "KNOWS", &[]);
        if i % 3 == 0 {
            b.rel(actors[i], actors[(i + 7) % actors.len()], "KNOWS", &[]);
        }
    }

    b.done()
}

fn assert_serial_parallel_parity(graph: &Graph, cypher: &str) {
    let serial = with_query_threads(1, || exec_cypher(graph, cypher));
    let parallel =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(graph, cypher)));
    assert_eq!(
        serial.rows, parallel.rows,
        "threads=1 vs threads=4 mismatch for query: {cypher}"
    );
}

fn assert_profile_parity(graph: &Graph, cypher: &str) {
    let rec1 = with_query_threads(1, || profiled(graph, cypher));
    let rec4 =
        with_min_parallel_work_units(1, || with_query_threads(4, || profiled(graph, cypher)));

    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| (r.stage, r.part, r.clause, r.kernel, r.rows))
            .collect()
    };
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "operator shape mismatch for: {cypher}"
    );

    let totals = |recs: &[ClauseMetricsRecord]| {
        recs.iter().fold(
            (
                0u64,
                0u64,
                0u64,
                0u64,
                0u64,
                crate::metrics::FrontierCounters::default(),
            ),
            |mut acc, r| {
                acc.0 += r.reads.node_reads;
                acc.1 += r.reads.hops;
                acc.2 += r.reads.neighbor_walks;
                acc.3 += r.expand_into.probes;
                acc.4 += r.expand_into.reversed;
                acc.5 += r.frontier;
                acc
            },
        )
    };
    assert_eq!(
        totals(&rec1),
        totals(&rec4),
        "PROFILE store-read/expand_into/frontier counter mismatch for: {cypher}"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn shared_read_view_guards_pending_writes() {
    let graph = parallel_fixture();
    let read_view = ExecGraph::read(&graph);
    assert!(read_view.shared_read_view().is_some());

    let clean_scratch = write_scratch(&graph);
    let clean_write_view = ExecGraph::write(&graph, &clean_scratch);
    assert!(clean_write_view.shared_read_view().is_some());

    let dirty_scratch = write_scratch(&graph);
    exec_write(&graph, &dirty_scratch, "CREATE (:Post {id: 999999})").unwrap();
    let dirty_write_view = ExecGraph::write(&graph, &dirty_scratch);
    assert!(dirty_write_view.shared_read_view().is_none());
}

#[test]
fn parallel_morsel_count_parity_across_streams_and_shapes() {
    let graph = parallel_fixture();
    let queries = [
        // AllNodes scan + 2-hop chain
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // Ids scan (label) + property filter + 2-hop chain
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WHERE m.score >= 5 RETURN count(*)",
        // LabelUnion (:Post|Comment) with overlapping :Post:Comment nodes
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // 3-hop chain (morsel_both_end_count)
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // 3-hop cycle (ExpandInto)
        "MATCH (a:Post|Comment)-[:LINK]->(b)-[:LINK]->(c)-[:LINK]->(a) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_star_degree_plan_parity() {
    let graph = parallel_fixture();
    let queries = [
        // Required 2-arm star on :Post|Comment
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
        // Required + OPTIONAL MATCH star on :Post|Comment
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(*)",
        // Required + OPTIONAL MATCH star with hub property filter
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post)-[:HAS_CREATOR]->(p:Person) WHERE m.score < 4 OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(m)",
        // AllNodes hub star
        "MATCH (t:Tag)<-[:HAS_TAG]-(m)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_ms_bfs_distinct_fold_parity() {
    let graph = parallel_fixture();
    let queries = [
        // Quantified var-length Shape B
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
        // Quantified var-length Shape A
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) WITH DISTINCT a, b RETURN count(*), count(DISTINCT a), count(DISTINCT b)",
        // Fixed-length chain Shape A
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WITH DISTINCT m, c RETURN count(*), count(DISTINCT m), count(DISTINCT c)",
        // Fixed-length chain Shape B
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(DISTINCT m), count(DISTINCT c)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_profile_shape_and_counter_parity() {
    let graph = parallel_fixture();
    let queries = [
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(*)",
        "MATCH (a:Post|Comment)-[:LINK]->(b)-[:LINK]->(c)-[:LINK]->(a) RETURN count(*)",
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WITH DISTINCT m, c RETURN count(*), count(DISTINCT m), count(DISTINCT c)",
    ];
    for q in queries {
        assert_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_cancellation_propagates_cleanly() {
    let graph = parallel_fixture();
    let token = CancelToken::new();
    token.cancel();
    let view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let params = BTreeMap::new();
    let queries = [
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
    ];
    for q in queries {
        let ir = parse_and_lower(q).unwrap();
        let logical = plan(ir, &mut |_| false).unwrap();
        let req = ExecRequest::new(&logical, &params, q);
        let outcome =
            with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)));
        assert!(
            matches!(outcome, Err(Error::Cancelled)),
            "expected Cancelled for {q}"
        );
    }
}

#[test]
fn parallel_uncommitted_writes_stay_serial_and_exact() {
    let graph = parallel_fixture();
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (t:Tag {id: 't0'}), (p:Person {id: 'p0'}) CREATE (m:Post {id: 'm_new', score: 9})-[:HAS_TAG]->(t), (m)-[:HAS_CREATOR]->(p)",
    )
    .unwrap();
    let view = ExecGraph::write(&graph, &scratch);
    let params = BTreeMap::new();
    let q = "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)";
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, q);

    let serial = with_query_threads(1, || execute(&view, &req)).unwrap();
    let parallel = with_query_threads(4, || execute(&view, &req)).unwrap();
    assert_eq!(serial.rows, parallel.rows);

    // Must include the uncommitted +1 hub compared to the committed snapshot.
    let committed = exec_cypher(&graph, q);
    let Value::Int(base_n) = committed.rows[0][0] else {
        panic!("expected int");
    };
    let Value::Int(overlay_n) = parallel.rows[0][0] else {
        panic!("expected int");
    };
    assert_eq!(overlay_n, base_n + 1);
}

#[test]
fn multi_hop_parallel_fanout_below_4096_starts_matches_serial_and_profile() {
    // 256 :User nodes with dense 3-hop cycles + 3-hop chains.
    let b = Builder::new();
    let users: Vec<_> = (0..256_i64)
        .map(|i| b.prop_node(&format!("u{i}"), &["User"], &[("id", Value::Int(i))]))
        .collect();
    for i in 0..users.len() {
        for off in [1usize, 2, 3, 5, 8] {
            b.rel(users[i], users[(i + off) % users.len()], "FRIEND", &[]);
        }
    }
    let graph = b.done();

    let queries = [
        // 3-hop chain (morsel_both_end_count + adaptive chunking)
        "MATCH (a:User)-[:FRIEND]->(b:User)-[:FRIEND]->(c:User)-[:FRIEND]->(d:User) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
        assert_profile_parity(&graph, q);
    }

    // 3-hop cycle: parallel WCOJ (worker-local CsrCache) AND parallel ExpandInto
    // (when WCOJ is disabled) both match serial results and PROFILE shape.
    let cycle =
        "MATCH (a:User)-[:FRIEND]->(b:User)-[:FRIEND]->(c:User)-[:FRIEND]->(a) RETURN count(*)";
    assert_serial_parallel_parity(&graph, cycle);
    assert_wcoj_profile_parity(&graph, cycle);
    crate::exec::join::intersect::with_wcoj_disabled(|| {
        assert_serial_parallel_parity(&graph, cycle);
        assert_profile_parity(&graph, cycle);
    });
}

fn assert_wcoj_profile_parity(graph: &Graph, cypher: &str) {
    let rec1 = with_query_threads(1, || profiled(graph, cypher));
    let rec4 =
        with_min_parallel_work_units(1, || with_query_threads(4, || profiled(graph, cypher)));

    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| (r.stage, r.part, r.clause, r.kernel, r.rows))
            .collect()
    };
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "WCOJ PROFILE operator shape mismatch: {cypher}"
    );
    let node_reads1: u64 = rec1.iter().map(|r| r.reads.node_reads).sum();
    let node_reads4: u64 = rec4.iter().map(|r| r.reads.node_reads).sum();
    assert_eq!(
        node_reads1, node_reads4,
        "WCOJ PROFILE node_reads mismatch: {cypher}"
    );
    let walks1: u64 = rec1.iter().map(|r| r.reads.neighbor_walks).sum();
    let walks4: u64 = rec4.iter().map(|r| r.reads.neighbor_walks).sum();
    assert!(
        walks1 > 0,
        "expected serial WCOJ neighbor_walks > 0: {cypher}"
    );
    assert!(
        walks4 >= walks1,
        "expected parallel WCOJ neighbor_walks ({walks4}) >= serial ({walks1}): {cypher}"
    );
}

/// Dense cyclic fixture with 160 vertices, parallel edges, and LSQB
/// q08/q09/q22-style relationships for parallel `EdgeExists` cross-filter
/// and WCOJ count tests.
fn wcoj_and_cross_filter_fixture() -> Graph {
    let b = Builder::new();
    let n = 160usize;
    let people: Vec<_> = (0..n as i64)
        .map(|i| {
            b.prop_node(
                &format!("p{i}"),
                &["Person"],
                &[("id", Value::Int(i)), ("bucket", Value::Int(i % 7))],
            )
        })
        .collect();
    let tags: Vec<_> = (0..12_i64)
        .map(|i| b.prop_node(&format!("tag{i}"), &["Tag"], &[("id", Value::Int(i))]))
        .collect();
    let msgs: Vec<_> = (0..160_i64)
        .map(|i| b.prop_node(&format!("msg{i}"), &["Message"], &[("id", Value::Int(i))]))
        .collect();

    for i in 0..n {
        // Triangles + 4-cycles on :KNOWS
        for off in [1usize, 2, 3, 4] {
            b.rel(people[i], people[(i + off) % n], "KNOWS", &[]);
        }
        // Add parallel :KNOWS edges on every 10th node to stress DifferentRelationships
        if i % 10 == 0 {
            b.rel(people[i], people[(i + 1) % n], "KNOWS", &[]);
        }
        // Wire Message -> Tag and Person -> Message for LSQB q08/q09 cross-filter shapes
        b.rel(msgs[i], tags[i % tags.len()], "HAS_TAG", &[]);
        b.rel(msgs[i], tags[(i + 3) % tags.len()], "HAS_TAG", &[]);
        b.rel(msgs[i], people[i], "HAS_CREATOR", &[]);
        b.rel(msgs[(i + 1) % n], msgs[i], "REPLY_OF", &[]);
        if i % 2 == 0 {
            b.rel(people[i], tags[i % tags.len()], "HAS_INTEREST", &[]);
        }
    }
    b.done()
}

#[test]
fn parallel_cross_filter_edge_exists_parity_and_profile() {
    let graph = wcoj_and_cross_filter_fixture();
    let queries = [
        // LSQB q08-shape: NOT EXISTS cross-slot edge filter on multi-hop chain
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Message)<-[:REPLY_OF]-(c:Message)-[:HAS_TAG]->(t2:Tag) WHERE NOT (c)-[:HAS_TAG]->(t) RETURN count(*)",
        // LSQB q09-shape: NOT EXISTS with undirected KNOWS cross-slot edge filter
        "MATCH (p1:Person)-[:KNOWS]-(p2:Person)-[:KNOWS]-(p3:Person) WHERE p1 <> p3 AND NOT (p1)-[:KNOWS]-(p3) RETURN count(*)",
        // Positive EXISTS cross-slot edge filter
        "MATCH (p1:Person)-[:KNOWS]->(p2:Person)-[:KNOWS]->(p3:Person) WHERE (p1)-[:KNOWS]->(p3) RETURN count(*)",
        // Positive EXISTS with endpoint label check
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Message)-[:HAS_CREATOR]->(p:Person) WHERE (p)-[:HAS_INTEREST]->(t) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
        assert_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_wcoj_count_parity_across_cycles_and_filters() {
    let graph = wcoj_and_cross_filter_fixture();
    let queries = [
        // Directed triangle (Pokec-style)
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Undirected triangle with parallel edges (DifferentRelationships)
        "MATCH (a:Person)-[:KNOWS]-(b:Person)-[:KNOWS]-(c:Person)-[:KNOWS]-(a) RETURN count(*)",
        // 4-cycle (LSQB q22-shape)
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(d:Person), (d)-[:KNOWS]->(a) RETURN count(*)",
        // 4-cycle with NodeBytecode vertex filter
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(d:Person), (d)-[:KNOWS]->(a) WHERE a.bucket < 4 AND c.bucket >= 2 RETURN count(*)",
        // Triangle with multi-variable residual WHERE
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) WHERE a.id < b.id AND b.id < c.id RETURN count(*)",
        // REPEATABLE ELEMENTS mode on parallel-edge triangles
        "MATCH REPEATABLE ELEMENTS (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
    ];

    for q in queries {
        crate::exec::join::intersect::take_wcoj_engagements();
        let serial = with_query_threads(1, || exec_cypher(&graph, q));
        let eng1 = crate::exec::join::intersect::take_wcoj_engagements();
        let parallel =
            with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, q)));
        let eng4 = crate::exec::join::intersect::take_wcoj_engagements();

        assert_eq!(
            serial.rows, parallel.rows,
            "WCOJ threads=1 vs threads=4 mismatch for: {q}"
        );
        assert!(eng1 > 0, "expected serial WCOJ engagement for: {q}");
        assert!(eng4 > 0, "expected parallel WCOJ engagement for: {q}");
        assert_wcoj_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_wcoj_uncommitted_writes_and_cancellation() {
    let graph = wcoj_and_cross_filter_fixture();
    let q =
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)";

    // Cancellation under threads=4
    let token = CancelToken::new();
    token.cancel();
    let cancel_view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let params = BTreeMap::new();
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, q);
    let outcome =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&cancel_view, &req)));
    assert!(matches!(outcome, Err(Error::Cancelled)));

    // Uncommitted write isolation: add an isolated triangle in scratch
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "CREATE (x:Person {id: 9001})-[:KNOWS]->(y:Person {id: 9002})-[:KNOWS]->(z:Person {id: 9003})-[:KNOWS]->(x)",
    )
    .unwrap();
    let write_view = ExecGraph::write(&graph, &scratch);
    let committed = exec_cypher(&graph, q);
    let serial = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let parallel = with_query_threads(4, || execute(&write_view, &req)).unwrap();
    assert_eq!(serial.rows, parallel.rows);
    let Value::Int(base_n) = committed.rows[0][0] else {
        panic!("expected int");
    };
    let Value::Int(overlay_n) = parallel.rows[0][0] else {
        panic!("expected int");
    };
    assert_eq!(overlay_n, base_n + 3);

    // Uncommitted write overlay on batched `EdgeExists` cross-filter path
    let cf_q = "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) \
                WHERE NOT (a)-[:KNOWS]->(c) RETURN count(*)";
    let cf_ir = parse_and_lower(cf_q).unwrap();
    let cf_logical = plan(cf_ir, &mut |_| false).unwrap();
    let cf_req = ExecRequest::new(&cf_logical, &params, cf_q);
    let cf_serial = with_query_threads(1, || execute(&write_view, &cf_req)).unwrap();
    let cf_parallel = with_query_threads(4, || execute(&write_view, &cf_req)).unwrap();
    assert_eq!(cf_serial.rows, cf_parallel.rows);
}

#[test]
fn parallel_wcoj_and_cross_filter_tombstones_and_disjunctive_labels() {
    let graph = wcoj_and_cross_filter_fixture();
    // Commit node and relationship deletions to exercise MVCC tombstone filtering
    // inside `NodeReadGuard::admits_labels_at` and `RelReadGuard::rel_ends_at`.
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (p:Person) WHERE p.id IN [0, 7, 14] DETACH DELETE p",
    )
    .unwrap();
    commit_scratch(&graph, scratch);

    let scratch2 = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch2,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.bucket = 0 AND b.bucket IN [1, 2] DELETE r",
    )
    .unwrap();
    commit_scratch(&graph, scratch2);

    let queries = [
        // Directed triangle over tombstoned graph
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Disjunctive label including a missing label
        "MATCH (a:Person|MissingLabel)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Missing label (zero matches)
        "MATCH (a:MissingLabel)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Cross-filter NOT EXISTS over tombstoned graph + disjunctive endpoint label
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person|MissingLabel) WHERE NOT (a)-[:KNOWS]->(c) RETURN count(*)",
        // Cross-filter EXISTS with missing label on endpoint
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) WHERE EXISTS { (a)-[:KNOWS]->(:MissingLabel) } RETURN count(*)",
    ];

    for q in queries {
        let serial = with_query_threads(1, || exec_cypher(&graph, q));
        let parallel =
            with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, q)));
        assert_eq!(
            serial.rows, parallel.rows,
            "tombstone/label threads=1 vs threads=4 mismatch for: {q}"
        );
    }
}
