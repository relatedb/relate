//! An ascending `ORDER BY n.k LIMIT N` window over a range-indexed label
//! without `IS NOT NULL` is served from complete range buckets when at least
//! N live non-null nodes exist (ADR-1020).
//!
//! Non-null values sort before nulls in Cypher ascending order. A prefix
//! proof reads at most N nodes from the index, strictly bounding transient
//! ID buffering to ≤ 2 KB (ADR-0555). When fewer than N live non-null nodes
//! exist, the path cleanly declines to the general scan to emit trailing
//! nulls.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::{first_column, first_column_ints, run, run_with_params};
use common::values::{int, params};
use relate::Value;
use relate_executor::{with_nullable_first_page_disabled, with_nullable_first_page_enabled};
use relate_test_support::rng::Rng;

fn reads_with_params(
    c: &mut relate::Connection,
    query: &str,
    args: BTreeMap<String, Value>,
) -> u64 {
    let result = run_with_params(c, &format!("PROFILE {query}"), args);
    tree_metric(plan(&result), |m| m.reads.node_reads)
}

fn reads(c: &mut relate::Connection, query: &str) -> u64 {
    reads_with_params(c, query, params(&[]))
}

#[test]
fn profile_plan_shape_ascending_first_page() {
    let mut c = connection();
    run(&mut c, "CREATE RANGE INDEX n_k FOR (n:N) ON (n.k)");
    run(
        &mut c,
        "UNWIND range(1, 4096) AS i CREATE (:N {k: i, v: 'val' + toString(i)})",
    );
    // 1 node without `k` property (null), so in DESC order row 1 is null and row 2 is 4096.
    run(&mut c, "CREATE (:N {other: 1})");

    // 1. Literal LIMIT 2: reads at most 2 nodes (not 4097!).
    let q_asc = "MATCH (n:N) RETURN n.k ORDER BY n.k LIMIT 2";
    let read_asc = reads(&mut c, q_asc);
    assert!(
        read_asc <= 2,
        "expected <= 2 node reads for ascending first page, got {read_asc}"
    );
    let rows_asc = run(&mut c, q_asc);
    assert_eq!(first_column_ints(&rows_asc), vec![1, 2]);

    // 2. $param limit: $k = 2 reads at most 2 nodes.
    let q_param = "MATCH (n:N) RETURN n.k ORDER BY n.k LIMIT $k";
    let read_param = reads_with_params(&mut c, q_param, params(&[("k", int(2))]));
    assert!(
        read_param <= 2,
        "expected <= 2 node reads with parameter limit, got {read_param}"
    );
    let rows_param = run_with_params(&mut c, q_param, params(&[("k", int(2))]));
    assert_eq!(first_column_ints(&rows_param), vec![1, 2]);

    // 3. Descending control: nulls sort FIRST in descending order.
    // Must fall back to full scan and return [null, 4096].
    let q_desc = "MATCH (n:N) RETURN n.k ORDER BY n.k DESC LIMIT 2";
    let read_desc = reads(&mut c, q_desc);
    assert!(
        read_desc >= 4096,
        "expected full scan (>= 4096 reads) for DESC, got {read_desc}"
    );
    let rows_desc = run(&mut c, q_desc);
    assert_eq!(
        first_column(&rows_desc),
        vec![Value::Null, Value::Int(4096)]
    );

    // 4. SKIP control: SKIP 1 LIMIT 2 stays on full scan.
    let q_skip = "MATCH (n:N) RETURN n.k ORDER BY n.k SKIP 1 LIMIT 2";
    let read_skip = reads(&mut c, q_skip);
    assert!(
        read_skip >= 4096,
        "expected full scan (>= 4096 reads) for SKIP, got {read_skip}"
    );
    let rows_skip = run(&mut c, q_skip);
    assert_eq!(first_column_ints(&rows_skip), vec![2, 3]);

    // 5. DISTINCT control without IS NOT NULL: stays on full scan.
    let q_dist = "MATCH (n:N) RETURN DISTINCT n.k ORDER BY n.k LIMIT 2";
    let read_dist = reads(&mut c, q_dist);
    assert!(
        read_dist >= 4096,
        "expected full scan for unguarded DISTINCT, got {read_dist}"
    );
    let rows_dist = run(&mut c, q_dist);
    assert_eq!(first_column_ints(&rows_dist), vec![1, 2]);
}

#[test]
fn edge_cases_nullable_first_page() {
    let mut c = connection();

    // Short prefix [1, null]: only 1 non-null node + 1 null node, LIMIT 2.
    // Index exhausts after 1 node, declines, full scan emits [1, null].
    run(&mut c, "CREATE RANGE INDEX short_k FOR (n:Short) ON (n.k)");
    run(&mut c, "CREATE (:Short {k: 1})");
    run(&mut c, "CREATE (:Short {other: 1})");
    let rows_short = run(&mut c, "MATCH (n:Short) RETURN n.k ORDER BY n.k LIMIT 2");
    assert_eq!(first_column(&rows_short), vec![Value::Int(1), Value::Null]);

    // All nulls [null, null]: 0 non-null nodes, LIMIT 2.
    run(
        &mut c,
        "CREATE RANGE INDEX all_null_k FOR (n:AllNull) ON (n.k)",
    );
    run(&mut c, "CREATE (:AllNull {other: 1})");
    run(&mut c, "CREATE (:AllNull {other: 2})");
    let rows_all_null = run(&mut c, "MATCH (n:AllNull) RETURN n.k ORDER BY n.k LIMIT 2");
    assert_eq!(first_column(&rows_all_null), vec![Value::Null, Value::Null]);

    // Deep page ending in null: 5 non-null + 2 null, LIMIT 6.
    run(&mut c, "CREATE RANGE INDEX deep_k FOR (n:Deep) ON (n.k)");
    run(&mut c, "UNWIND range(1, 5) AS i CREATE (:Deep {k: i})");
    run(&mut c, "UNWIND range(1, 2) AS i CREATE (:Deep {other: i})");
    let rows_deep = run(&mut c, "MATCH (n:Deep) RETURN n.k ORDER BY n.k LIMIT 6");
    assert_eq!(
        first_column(&rows_deep),
        vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
            Value::Int(5),
            Value::Null,
        ]
    );

    // Giant tied bucket: 500 nodes all with k = 1, LIMIT 2.
    // Bounded buffer takes only 2 nodes and counts <= 2 node reads.
    run(
        &mut c,
        "CREATE RANGE INDEX giant_k FOR (n:GiantTies) ON (n.k)",
    );
    run(
        &mut c,
        "UNWIND range(1, 500) AS i CREATE (:GiantTies {k: 1, id: i})",
    );
    let q_giant = "MATCH (n:GiantTies) RETURN n.k ORDER BY n.k LIMIT 2";
    let read_giant = reads(&mut c, q_giant);
    assert!(
        read_giant <= 2,
        "expected <= 2 node reads on giant tied bucket, got {read_giant}"
    );
    let rows_giant = run(&mut c, q_giant);
    assert_eq!(first_column_ints(&rows_giant), vec![1, 1]);

    // Deleted/stale postings: delete first 2 keys, next live keys returned.
    run(&mut c, "CREATE RANGE INDEX stale_k FOR (n:Stale) ON (n.k)");
    run(&mut c, "UNWIND range(1, 4) AS i CREATE (:Stale {k: i})");
    run(&mut c, "MATCH (n:Stale) WHERE n.k <= 2 DELETE n");
    let rows_stale = run(&mut c, "MATCH (n:Stale) RETURN n.k ORDER BY n.k LIMIT 2");
    assert_eq!(first_column_ints(&rows_stale), vec![3, 4]);
}

#[test]
fn adr_1010_differential_on_off_parity() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for iteration in 0..12 {
        let mut c = connection();
        let label = format!("Diff{iteration}");
        run(
            &mut c,
            &format!("CREATE RANGE INDEX {label}_k FOR (n:{label}) ON (n.k)"),
        );

        let total_nodes = 15 + (rng.next_u64() % 25) as usize;
        let null_percent = (rng.next_u64() % 100) as u32;
        let num_distinct_keys = 1 + (rng.next_u64() % 6) as i64;
        let use_strings = rng.next_u64().is_multiple_of(2);

        for i in 0..total_nodes {
            let is_null = ((rng.next_u64() % 100) as u32) < null_percent;
            if is_null {
                run(&mut c, &format!("CREATE (:{label} {{id: {i}}})"));
            } else {
                let key_num = (rng.next_u64() as i64).rem_euclid(num_distinct_keys);
                if use_strings {
                    let key_str = format!("str_{key_num}");
                    run(
                        &mut c,
                        &format!("CREATE (:{label} {{k: '{key_str}', id: {i}}})"),
                    );
                } else {
                    run(
                        &mut c,
                        &format!("CREATE (:{label} {{k: {key_num}, id: {i}}})"),
                    );
                }
            }
        }

        // Randomly delete some nodes to exercise stale postings.
        if rng.next_u64().is_multiple_of(3) {
            run(
                &mut c,
                &format!("MATCH (n:{label}) WHERE n.id % 3 = 0 DELETE n"),
            );
        }

        for limit in 1..=8 {
            let query = format!("MATCH (n:{label}) RETURN n.k ORDER BY n.k LIMIT {limit}");

            let rows_on = with_nullable_first_page_enabled(|| run(&mut c, &query)).rows;
            let rows_off = with_nullable_first_page_disabled(|| run(&mut c, &query)).rows;

            assert_eq!(
                rows_on, rows_off,
                "differential mismatch on iteration {iteration} with limit {limit}: ON != OFF"
            );

            for skip in 0..=3 {
                let q =
                    format!("MATCH (n:{label}) RETURN n.k ORDER BY n.k SKIP {skip} LIMIT {limit}");
                let on = with_nullable_first_page_enabled(|| run(&mut c, &q)).rows;
                let off = with_nullable_first_page_disabled(|| run(&mut c, &q)).rows;
                assert_eq!(
                    on, off,
                    "differential mismatch on iteration {iteration} with skip {skip} limit {limit}"
                );
            }
        }
    }
}

#[test]
fn secondary_order_by_keys_keep_full_scan_to_preserve_tie_breaking() {
    let mut c = connection();
    run(&mut c, "CREATE RANGE INDEX tie_k FOR (n:TieN) ON (n.k)");
    // 10 nodes with tied k = 1 and varying i = 1..=10.
    run(
        &mut c,
        "UNWIND range(1, 10) AS i CREATE (:TieN {k: 1, i: i})",
    );
    // Secondary ORDER BY n.i DESC should return [(1, 10), (1, 9)].
    let q = "MATCH (n:TieN) RETURN n.k, n.i ORDER BY n.k, n.i DESC LIMIT 2";
    let rows = run(&mut c, q);
    assert_eq!(
        rows.rows,
        vec![
            vec![Value::Int(1), Value::Int(10)],
            vec![Value::Int(1), Value::Int(9)],
        ]
    );
    let read = reads(&mut c, q);
    assert!(
        read >= 10,
        "expected full scan (>= 10 reads) for secondary ORDER BY, got {read}"
    );
}

#[test]
fn literal_zero_skip_keeps_first_page_proof() {
    let mut c = connection();
    run(&mut c, "CREATE RANGE INDEX n_k FOR (n:N) ON (n.k)");
    run(&mut c, "UNWIND range(1,64) AS i CREATE (:N {k:i})");
    run(&mut c, "CREATE (:N)");
    let q = "MATCH (n:N) RETURN n.k ORDER BY n.k SKIP 0 LIMIT 2";
    assert_eq!(first_column_ints(&run(&mut c, q)), vec![1, 2]);
    assert!(reads(&mut c, q) <= 2);
    let tail = run(
        &mut c,
        "MATCH (n:N) RETURN n.k ORDER BY n.k SKIP 63 LIMIT 2",
    );
    assert_eq!(tail.rows, vec![vec![Value::Int(64)], vec![Value::Null]]);
    let all = run(
        &mut c,
        "MATCH (n:N) RETURN n.k ORDER BY n.k SKIP 0 LIMIT 65",
    );
    assert_eq!(all.rows.len(), 65);
    assert_eq!(all.rows[64][0], Value::Null);
}

#[test]
fn cached_first_page_rechecks_offset_on_each_execution() {
    let mut c = connection();
    run(&mut c, "CREATE RANGE INDEX n_k FOR (n:N) ON (n.k)");
    run(&mut c, "UNWIND range(1,64) AS i CREATE (:N {k:i})");
    run(&mut c, "CREATE (:N)");
    let q = "MATCH (n:N) RETURN n.k ORDER BY n.k SKIP $s LIMIT 2";
    for off in [0, 1, 0] {
        let args = params(&[("s", int(off))]);
        let result = run_with_params(&mut c, q, args.clone());
        assert_eq!(first_column_ints(&result), vec![off + 1, off + 2]);
        let n = reads_with_params(&mut c, q, args);
        if off == 0 {
            assert!(n <= 2);
        } else {
            assert!(n >= 64);
        }
    }
}

#[test]
fn skip_zero_first_page_survives_syntactic_perturbations() {
    let mut c = connection();
    run(&mut c, "CREATE RANGE INDEX n_i FOR (n:N) ON (n.i)");
    run(&mut c, "UNWIND range(1,4096) AS i CREATE (:N {i:i})");
    run(&mut c, "CREATE (:N)");
    for q in [
        "MATCH (n:N) RETURN n.i AS x ORDER BY x SKIP 0 LIMIT 2",
        "MATCH (n:N) RETURN n.i ORDER BY n.i SKIP 0 LIMIT 2",
        "MATCH (n:N) RETURN n.i AS x ORDER BY x LIMIT 2",
    ] {
        assert_eq!(first_column_ints(&run(&mut c, q)), vec![1, 2], "{q}");
        let n = reads(&mut c, q);
        assert!(n <= 2, "{q}: {n} reads");
    }
    let q = "MATCH (n:N) RETURN n.i AS x ORDER BY x SKIP $s LIMIT $l";
    let args = |s, l| params(&[("s", int(s)), ("l", int(l))]);
    assert!(reads_with_params(&mut c, q, args(0, 2)) <= 2);
    // A nonzero offset and a descending order stay on the general scan.
    assert!(reads_with_params(&mut c, q, args(1, 2)) >= 4096);
    let d = "MATCH (n:N) RETURN n.i AS x ORDER BY x DESC SKIP 0 LIMIT 2";
    assert!(reads(&mut c, d) >= 4096);
}
