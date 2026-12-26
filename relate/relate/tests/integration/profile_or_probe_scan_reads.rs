//! PROFILE read accounting for a partial OR lookup (issue #2699). One OR arm
//! an index serves and one arm no seek serves — a literal `true`, an
//! unfiltered range — makes the candidate funnel probe the served arm,
//! decline the union, and materialize the whole label. The clause must report
//! the probe AND every scanned node, not the probe alone; the plain scan and
//! the pure two-key lookup keep their own counts. Every spelling (reordered
//! operands, `$param` vs literal, inline vs clause `WHERE`, an unfiltered
//! range arm) reports the same reads, and the answers never change.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::{run, run_with_params};
use relate::{Connection, Value};

const NODES: i64 = 64;

/// One `:N {i: 1..NODES}` population; `j` is left unset, so `n.j > 0`
/// matches nothing and stays an unserved range arm.
fn graph() -> Connection {
    let mut c = connection();
    run(
        &mut c,
        &format!("UNWIND range(1, {NODES}) AS i CREATE (:N {{i: i}})"),
    );
    c
}

/// The PROFILE db hits (node reads) and the answer's single count.
fn reads_and_count(c: &mut Connection, query: &str, params: BTreeMap<String, Value>) -> (u64, i64) {
    let res = run_with_params(c, &format!("PROFILE {query}"), params);
    assert_eq!(res.rows.len(), 1, "{query}: one aggregate row");
    let Value::Int(count) = res.rows[0][0] else {
        panic!("{query}: count is an int: {:?}", res.rows);
    };
    (tree_metric(plan(&res), |m| m.db_hits), count)
}

/// The bug: `n.i = 1 OR true` scans every node after probing `n.i = 1`. The
/// reads are the probe plus the scan, not the probe alone; both operand
/// orders agree, and the answer is the whole label as `true` alone answers.
#[test]
fn a_partial_or_lookup_reports_the_fallback_scan() {
    let mut c = graph();
    let (plain_reads, plain_count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE true RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(plain_reads, NODES as u64, "the plain scan reads every node");
    assert_eq!(plain_count, NODES);

    for predicate in ["n.i = 1 OR true", "true OR n.i = 1"] {
        let query = format!("MATCH (n:N) WHERE {predicate} RETURN count(*) AS c");
        let (reads, count) = reads_and_count(&mut c, &query, BTreeMap::new());
        assert_eq!(count, plain_count, "{predicate}: the answer is unchanged");
        assert_eq!(
            reads,
            NODES as u64 + 1,
            "{predicate}: the probe plus the fallback scan, not the probe alone"
        );
    }
}

/// A two-key OR lookup (every arm served) stays its two index reads — the
/// scan tail's charge never fires and nothing is double counted.
#[test]
fn a_pure_two_key_lookup_stays_its_two_reads() {
    let mut c = graph();
    let (reads, count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE n.i = 1 OR n.i = 2 RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(count, 2);
    assert_eq!(reads, 2, "one read per served key, no scan charge");
}

/// Every spelling of the partial lookup reports the same reads and answer:
/// `$param` for the literal, the inline node-pattern `WHERE`, and an
/// unserved range arm instead of the literal `true`.
#[test]
fn every_partial_lookup_spelling_reports_the_same_reads() {
    let mut c = graph();
    let expected_reads = NODES as u64 + 1;

    // The canonical clause WHERE with a literal.
    let (literal_reads, literal_count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE n.i = 1 OR true RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(literal_reads, expected_reads);
    assert_eq!(literal_count, NODES);

    // $param instead of the literal value.
    let params = BTreeMap::from([("k".to_string(), Value::Int(1))]);
    let (param_reads, param_count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE n.i = $k OR true RETURN count(*) AS c",
        params,
    );
    assert_eq!(param_reads, literal_reads);
    assert_eq!(param_count, literal_count);

    // Inline node-pattern WHERE.
    let (inline_reads, inline_count) = reads_and_count(
        &mut c,
        "MATCH (n:N WHERE n.i = 1 OR true) RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(inline_reads, literal_reads);
    assert_eq!(inline_count, literal_count);

    // An unserved range arm instead of the literal true: the answer narrows
    // to the equality's node, the reads are still the probe plus the scan.
    let (range_reads, range_count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE n.i = 1 OR n.j > 0 RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(range_reads, expected_reads);
    assert_eq!(range_count, 1, "only i = 1; j is unset");

    // A range arm the crossover declines to the scan also keeps the probe:
    // `n.i > 2` matches every node past i = 2 beside `n.i = 1`.
    let (gt_reads, gt_count) = reads_and_count(
        &mut c,
        "MATCH (n:N) WHERE n.i = 1 OR n.i > 2 RETURN count(*) AS c",
        BTreeMap::new(),
    );
    assert_eq!(gt_reads, expected_reads);
    assert_eq!(gt_count, NODES - 1, "i = 1 plus i = 3..NODES");
}
