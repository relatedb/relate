//! Issue 2580: `count(expr) > 0` (and `>= 1`) — with or without `DISTINCT`,
//! since a non-null value above zero is the same existence question — answers
//! at the first row whose counted expression is non-null, so a row after it
//! is never evaluated. That early exit is sound only when nothing it skips
//! could raise: the counted expression, the pattern's inline predicates and
//! the clause `WHERE` must all be proven raise-free. Otherwise the full
//! aggregate runs and the error surfaces in every insertion order — an
//! error the aggregate raises is never hidden (ADR-0809 §4).
//!
//! Raise-free spans keep the probe, and the probe-on/probe-off answers
//! agree over generated data. The probe's plan signal is the scan's `Rows`
//! (ADR-0866: a fold that stops early never counted them, so the operator
//! reports none) — a label scan's `DbHits` is its posting population either
//! way, so it cannot separate the two paths. Over a multi-hop pattern the
//! walk's store work does separate them, and the reproduction of issue 2583
//! reads that total directly.

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node, metrics, plan, tree_metric};
use common::rows::{assert_division_by_zero, first_column_bools, rows, run, run_with_params};
use relate::Value;

/// The population the `PROFILE` cases scan.
const NODES: i64 = 40;

/// One `:N` per `k` in `1..=NODES`, created in that id order.
fn seed_wide(conn: &mut relate::Connection) {
    let nodes = (1..=NODES)
        .map(|k| format!("(:N {{k: {k}}})"))
        .collect::<Vec<_>>()
        .join(", ");
    run(conn, &format!("CREATE {nodes}"));
}

/// Two `:N` nodes with `k` values in the given insertion (= id) order.
fn seed_pair(conn: &mut relate::Connection, order: [i64; 2]) {
    run(
        conn,
        &format!("CREATE (:N {{k: {}}}), (:N {{k: {}}})", order[0], order[1]),
    );
}

/// The matched rows the scan reports: `None` exactly when the clause was
/// answered by an existence probe that stopped at its first qualifying
/// binding (ADR-0866), `Some(population)` on the full-aggregate path.
fn scan_rows(result: &relate::QueryResult) -> Option<u64> {
    let root = plan(result);
    assert_eq!(
        metrics(find_node(root, "EagerAggregation").expect("an aggregate operator"))
            .and_then(|metrics| metrics.rows),
        Some(1),
        "the statement ran and answered one row"
    );
    metrics(find_node(root, "NodeByLabelScan").expect("a label scan")).and_then(|m| m.rows)
}

/// Both insertion orders must raise the division by zero for every listed
/// query — the one harness the two raise-order tests share.
fn raises_in_either_order(queries: &[&str]) {
    for order in [[1, 0], [0, 1]] {
        let mut conn = connection();
        seed_pair(&mut conn, order);
        for query in queries {
            assert_division_by_zero(&mut conn, query);
        }
    }
}

/// The bug: the probe stopped at the first non-null `1/n.k`, so the later
/// `k = 0` row was never evaluated and the answer depended on insertion
/// order. Both orders now raise, for `> 0` and `>= 1` alike.
#[test]
fn a_raising_counted_expression_raises_in_either_insertion_order() {
    raises_in_either_order(&[
        "MATCH (n:N) RETURN count(DISTINCT 1/n.k) > 0 AS hit",
        "MATCH (n:N) RETURN count(DISTINCT 1/n.k) >= 1 AS hit",
    ]);
}

/// The filter variant: the raise sits in the clause `WHERE`, which the
/// probe skips once a later row is past it. Both orders raise, and the
/// same statement that also projects `count(*)` (which forces the full
/// aggregate) raises exactly the same way.
#[test]
fn a_raising_filter_raises_in_either_insertion_order() {
    raises_in_either_order(&[
        "MATCH (n:N) WHERE 1/n.k = 1 RETURN count(DISTINCT n.k) > 0 AS hit",
        "MATCH (n:N) WHERE 1/n.k = 1 RETURN count(DISTINCT n.k) > 0 AS hit, count(*) AS c",
    ]);
}

/// The non-distinct spelling carries the same raise-safety gate (issue
/// 2583 reuses the issue 2580 probe): `count(1/n.k) > 0` evaluates the
/// counted expression on every matched row in the full aggregate, so a
/// later `k = 0` row raises whichever position it occupies. An early exit
/// at the first non-null `1/n.k` would hide it, so the gate declines the
/// span.
#[test]
fn a_raising_non_distinct_count_raises_in_either_insertion_order() {
    raises_in_either_order(&[
        "MATCH (n:N) RETURN count(1/n.k) > 0 AS hit",
        "MATCH (n:N) RETURN count(1/n.k) >= 1 AS hit",
        "MATCH (n:N) WHERE 1/n.k = 1 RETURN count(n.k) > 0 AS hit",
    ]);
}

/// A raise-free span keeps the early exit, across the recognised
/// spellings: a property read or `id()` of the matched element, the clause
/// `WHERE`, an inline element predicate, `>= 1`, and a threshold literal or
/// parameter. The mirrored `0 < count(…)` spelling never decoded — the
/// recognizer reads the comparison's left-hand count — so it keeps the full
/// aggregate and the same answer.
#[test]
fn raise_free_spans_keep_the_probe() {
    let mut conn = connection();
    seed_wide(&mut conn);
    for query in [
        "PROFILE MATCH (n:N) RETURN count(DISTINCT n.k) > 0 AS hit",
        "PROFILE MATCH (n:N) WHERE n.k > 0 RETURN count(DISTINCT n.k) > 0 AS hit",
        "PROFILE MATCH (n:N WHERE n.k > 0) RETURN count(DISTINCT n.k) > 0 AS hit",
        "PROFILE MATCH (n:N) RETURN count(DISTINCT n.k) >= 1 AS hit",
        "PROFILE MATCH (n:N) RETURN count(DISTINCT id(n)) > 0 AS hit",
    ] {
        let result = run(&mut conn, query);
        assert_eq!(first_column_bools(&result), [true], "{query}");
        assert_eq!(
            scan_rows(&result),
            None,
            "{query}: the probe must still stop at the first qualifying row"
        );
    }
    // A parameter threshold resolving to `> 0` takes the probe just as the
    // literal did (ADR-0503).
    let result = run_with_params(
        &mut conn,
        "PROFILE MATCH (n:N) RETURN count(DISTINCT n.k) > $zero AS hit",
        [(String::from("zero"), Value::Int(0))].into(),
    );
    assert_eq!(first_column_bools(&result), [true]);
    assert_eq!(
        scan_rows(&result),
        None,
        "the parameter threshold keeps the probe"
    );

    // The mirrored spelling: same answer, full aggregate.
    let mirrored = run(
        &mut conn,
        "PROFILE MATCH (n:N) RETURN 0 < count(DISTINCT n.k) AS hit",
    );
    assert_eq!(first_column_bools(&mirrored), [true]);
    assert_eq!(
        scan_rows(&mirrored),
        Some(NODES as u64),
        "the mirrored spelling always ran the full aggregate"
    );
}

/// Issue 2583: `count(x) > 0` asks the same existence question as
/// `count(DISTINCT x) > 0` — at least one matched row's `x` is non-null —
/// so the same probe stops both at the first qualifying row. The plan
/// signal is unchanged for every spelling (`null` scan rows), including
/// the mirrored comparison's decline and `count(*)`, which counts rows,
/// not non-null values, and is a different question.
#[test]
fn a_non_distinct_property_count_keeps_the_probe() {
    let mut conn = connection();
    seed_wide(&mut conn);
    let probed = [
        "PROFILE MATCH (n:N) RETURN count(n.k) > 0 AS hit",
        "PROFILE MATCH (n:N) RETURN count(n.k) >= 1 AS hit",
        "PROFILE MATCH (n:N) WHERE n.k > 0 RETURN count(n.k) > 0 AS hit",
        "PROFILE MATCH (n:N WHERE n.k > 0) RETURN count(n.k) > 0 AS hit",
        "PROFILE MATCH (n:N) WHERE n.k >= 0 AND n.k < 100 RETURN count(n.k) > 0 AS hit",
    ];
    // The threshold as a parameter resolves to the literal's probe
    // (ADR-0503), for `> 0` and `>= 1` alike.
    for (threshold, query) in [
        (
            0,
            "PROFILE MATCH (n:N) RETURN count(n.k) > $threshold AS hit",
        ),
        (
            1,
            "PROFILE MATCH (n:N) RETURN count(n.k) >= $threshold AS hit",
        ),
    ] {
        let result = run_with_params(
            &mut conn,
            query,
            [(String::from("threshold"), Value::Int(threshold))].into(),
        );
        assert_eq!(first_column_bools(&result), [true], "{query}");
        assert_eq!(
            scan_rows(&result),
            None,
            "{query}: the parameter threshold keeps the probe"
        );
    }
    for query in probed {
        let result = run(&mut conn, query);
        assert_eq!(first_column_bools(&result), [true], "{query}");
        assert_eq!(
            scan_rows(&result),
            None,
            "{query}: the probe must stop at the first qualifying row"
        );
    }

    // The mirrored spelling keeps the full aggregate: same answer, every
    // row read.
    let mirrored = run(
        &mut conn,
        "PROFILE MATCH (n:N) RETURN 0 < count(n.k) AS hit",
    );
    assert_eq!(first_column_bools(&mirrored), [true]);
    assert_eq!(
        scan_rows(&mirrored),
        Some(NODES as u64),
        "the mirrored spelling always ran the full aggregate"
    );
    // `count(*)` counts rows rather than non-null values, never probes.
    let star = run(&mut conn, "PROFILE MATCH (n:N) RETURN count(*) > 0 AS hit");
    assert_eq!(first_column_bools(&star), [true]);
    assert_eq!(
        scan_rows(&star),
        Some(NODES as u64),
        "count(*) is not the existence probe's question"
    );
}

/// The issue's reproduction: one `:A` with 4,096 `:R` neighbours. The
/// non-distinct property count answers at the first neighbour with a
/// non-null `n.i`, exactly as its `DISTINCT` twin does, so the walk's
/// store work (`DbHits`, summed over the plan) is the same small total in
/// every spelling rather than one access per neighbour. The reversed
/// pattern spelling asks the same question and lands on the same total.
#[test]
fn the_property_count_reproduction_stops_like_its_distinct_twin() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE (a:A) WITH a UNWIND range(1, 4096) AS i \
         CREATE (a)-[:R {k: i}]->(:N {i: i, k: i % 16})",
    );
    let mut totals = Vec::new();
    for (query, param) in [
        (
            "PROFILE MATCH (a:A)-[:R]->(n:N) RETURN count(DISTINCT n.i) > 0 AS hit",
            None,
        ),
        (
            "PROFILE MATCH (a:A)-[:R]->(n:N) RETURN count(n.i) > 0 AS hit",
            None,
        ),
        (
            "PROFILE MATCH (a:A)-[:R]->(n:N) RETURN count(n.i) > $v AS hit",
            Some(0),
        ),
        (
            "PROFILE MATCH (n:N)<-[:R]-(a:A) RETURN count(n.i) > 0 AS hit",
            None,
        ),
    ] {
        let result = match param {
            Some(v) => run_with_params(
                &mut conn,
                query,
                [(String::from("v"), Value::Int(v))].into(),
            ),
            None => run(&mut conn, query),
        };
        assert_eq!(first_column_bools(&result), [true], "{query}");
        totals.push((query, tree_metric(plan(&result), |m| m.db_hits)));
    }
    let (_, twin) = totals[0];
    for (query, total) in &totals {
        assert_eq!(
            *total, twin,
            "{query}: the same probe answers the same store work as the DISTINCT twin"
        );
    }
    assert!(
        twin < 100,
        "the probe stopped at the first non-null n.i, not after 4,096 neighbours: {twin} db hits"
    );
}

/// The probe declines only the shapes that can raise, never the answer: a
/// counted expression the safety grammar cannot prove (a `coalesce` over
/// the very same property) takes the full aggregate, and the two spellings
/// agree over generated data — integers, floats, strings and booleans, with
/// duplicates, and missing/null properties — for `> 0` and `>= 1` alike.
#[test]
fn probe_on_and_off_paths_answer_alike_over_generated_data() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE (:T {k: 1}), (:T {k: 1}), (:T {k: 2}), (:T {k: 2.5}), \
         (:T {k: 'x'}), (:T {k: true}), (:T {}), (:T {}), (:T {k: null})",
    );
    for (probe, full, full_rows) in [
        (
            "MATCH (n:T) RETURN count(DISTINCT n.k) > 0 AS hit",
            "MATCH (n:T) RETURN count(DISTINCT coalesce(n.k, n.k)) > 0 AS hit",
            9,
        ),
        (
            "MATCH (n:T) RETURN count(DISTINCT n.k) >= 1 AS hit",
            "MATCH (n:T) RETURN count(DISTINCT coalesce(n.k, n.k)) >= 1 AS hit",
            9,
        ),
        (
            "MATCH (n:T) WHERE n.k IS NOT NULL RETURN count(DISTINCT n.k) > 0 AS hit",
            "MATCH (n:T) WHERE n.k IS NOT NULL \
             RETURN count(DISTINCT coalesce(n.k, n.k)) > 0 AS hit",
            6,
        ),
        (
            "MATCH (n:T) RETURN count(n.k) > 0 AS hit",
            "MATCH (n:T) RETURN count(coalesce(n.k, n.k)) > 0 AS hit",
            9,
        ),
        (
            "MATCH (n:T) RETURN count(n.k) >= 1 AS hit",
            "MATCH (n:T) RETURN count(coalesce(n.k, n.k)) >= 1 AS hit",
            9,
        ),
        (
            "MATCH (n:T) WHERE n.k IS NOT NULL RETURN count(n.k) > 0 AS hit",
            "MATCH (n:T) WHERE n.k IS NOT NULL \
             RETURN count(coalesce(n.k, n.k)) > 0 AS hit",
            6,
        ),
    ] {
        let probed = run(&mut conn, &format!("PROFILE {probe}"));
        let counted = run(&mut conn, &format!("PROFILE {full}"));
        assert_eq!(
            first_column_bools(&probed),
            first_column_bools(&counted),
            "{probe} vs {full}"
        );
        assert_eq!(scan_rows(&probed), None, "{probe}: the probe still fires");
        assert_eq!(
            scan_rows(&counted),
            Some(full_rows),
            "{full}: the unprovable expression reads every surviving row"
        );
    }
    // The two count spellings agree on this mixed population, nulls and
    // duplicates included (`count` never counts nulls either way).
    for (distinct, plain) in [
        (
            "MATCH (n:T) RETURN count(DISTINCT n.k) > 0 AS hit",
            "MATCH (n:T) RETURN count(n.k) > 0 AS hit",
        ),
        (
            "MATCH (n:T) RETURN count(DISTINCT n.k) >= 1 AS hit",
            "MATCH (n:T) RETURN count(n.k) >= 1 AS hit",
        ),
    ] {
        assert_eq!(
            first_column_bools(&run(&mut conn, distinct)),
            first_column_bools(&run(&mut conn, plain)),
            "{distinct} vs {plain}"
        );
    }
    // An all-null population answers false through both paths; `count(*)`
    // counts the rows themselves and answers true.
    let mut nulls = connection();
    run(&mut nulls, "CREATE (:T {}), (:T {})");
    for query in [
        "MATCH (n:T) RETURN count(DISTINCT n.k) > 0 AS hit",
        "MATCH (n:T) RETURN count(DISTINCT coalesce(n.k, n.k)) > 0 AS hit",
        "MATCH (n:T) RETURN count(n.k) > 0 AS hit",
        "MATCH (n:T) RETURN count(coalesce(n.k, n.k)) > 0 AS hit",
    ] {
        assert_eq!(
            first_column_bools(&run(&mut nulls, query)),
            [false],
            "{query}"
        );
    }
    assert_eq!(
        first_column_bools(&run(&mut nulls, "MATCH (n:T) RETURN count(*) > 0 AS hit")),
        [true],
        "count(*) asks how many rows matched, not how many values are non-null"
    );
    // An empty population answers false through the probe and the full
    // aggregate alike.
    let mut empty = connection();
    for query in [
        "MATCH (n:T) RETURN count(n.k) > 0 AS hit",
        "MATCH (n:T) RETURN count(DISTINCT n.k) > 0 AS hit",
        "MATCH (n:T) RETURN count(coalesce(n.k, n.k)) > 0 AS hit",
    ] {
        assert_eq!(
            first_column_bools(&run(&mut empty, query)),
            [false],
            "{query}"
        );
    }
}

/// A declined probe still counts `DISTINCT` values exactly — the gate omits
/// the early exit, never a row or a distinct key.
#[test]
fn a_declined_probe_keeps_the_distinct_count() {
    let mut conn = connection();
    seed_wide(&mut conn);
    run(&mut conn, "CREATE (:N {k: 1}), (:N {})");
    assert_eq!(
        rows(
            &mut conn,
            "MATCH (n:N) RETURN count(DISTINCT coalesce(n.k, n.k)) AS c"
        ),
        vec![vec![Value::Int(NODES)]],
        "the probe-declining spelling counts the same {NODES} distinct keys"
    );
}
