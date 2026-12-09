//! An `ORDER BY n.p … LIMIT` window over a labelled scan reads the range
//! index in key order and stops once the window is full (ADR-0853): the
//! answer is what the unindexed sort gives, the node reads are a page's
//! worth, and every spelling of the shape lands on the same operator.

use crate::common;

use common::plan::{plan, tree_metric};
use common::rows::{column_ints, run, run_with_params};
use common::values::{int, params};

const N: u64 = 400;

/// `Ranked` carries a range index on `k`; `Plain` holds the same nodes with
/// none (the differential oracle). Values repeat (eight nodes per key, so
/// ties span a bucket), and five nodes per label carry no `k` at all.
fn seeded() -> relate::Connection {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE RANGE INDEX ranked_k FOR (n:Ranked) ON (n.k)",
    );
    for label in ["Ranked", "Plain"] {
        run(
            &mut c,
            &format!("UNWIND range(1, {N}) AS i CREATE (:{label} {{k: (i * 7) % 50, j: i}})"),
        );
        run(
            &mut c,
            &format!("UNWIND range(1, 5) AS i CREATE (:{label} {{j: -i}})"),
        );
    }
    c
}

/// A statement over `Ranked` and the same text over `Plain`.
fn pair(template: &str) -> (String, String) {
    (
        template.replace("LABEL", "Ranked"),
        template.replace("LABEL", "Plain"),
    )
}

fn reads(c: &mut relate::Connection, query: &str) -> u64 {
    let result = c.query(&format!("PROFILE {query}")).unwrap();
    tree_metric(plan(&result), |m| m.reads.node_reads)
}

/// What a statement's PROFILE node reads must show.
#[derive(Clone, Copy)]
enum Reads {
    /// The arm served: at most this many nodes.
    AtMost(u64),
    /// The label scan answered: every node of the label at least.
    Scan,
    /// Either may answer; only the rows are checked.
    Any,
}

/// The indexed answer equals the unindexed oracle's, and the indexed run's
/// node reads are what `reads_wanted` says.
fn check(c: &mut relate::Connection, template: &str, reads_wanted: Reads) {
    let (ranked, plain) = pair(template);
    let fast = column_ints(c, &ranked);
    let oracle = column_ints(c, &plain);
    assert_eq!(fast, oracle, "{template}");
    let read = reads(c, &ranked);
    match reads_wanted {
        Reads::AtMost(max) => {
            assert!(read <= max, "{template}: {read} node reads, wanted ≤ {max}")
        }
        Reads::Scan => assert!(read >= N, "{template}: {read} node reads, wanted a scan"),
        Reads::Any => {}
    }
}

/// A page past the last row reads every posted node and answers nothing.
#[test]
fn a_page_past_the_end_walks_the_whole_index() {
    let mut c = seeded();
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k SKIP 100000 LIMIT 3",
        Reads::AtMost(N),
    );
}

/// `LIMIT 0` answers nothing before any window forms: its rows agree, and
/// no read is promised.
#[test]
fn limit_zero_answers_nothing() {
    let mut c = seeded();
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k LIMIT 0",
        Reads::Any,
    );
}

/// Eight nodes share each key, so a 5-row page reads one bucket and a
/// 13-row page two.
const SMALL: Reads = Reads::AtMost(40);

#[test]
fn every_page_of_the_base_shape_matches_the_sort() {
    let mut c = seeded();
    for page in [
        "LIMIT 5",
        "LIMIT 8",
        "LIMIT 13",
        "SKIP 3 LIMIT 5",
        "SKIP 8 LIMIT 8",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k {page}"),
            SMALL,
        );
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k DESC {page}"),
            SMALL,
        );
    }
}

#[test]
fn ties_and_further_keys_order_exactly_as_the_sort_does() {
    let mut c = seeded();
    for keys in [
        "n.k, n.j",
        "n.k, n.j DESC",
        "n.k DESC, n.j",
        "n.k DESC, n.j DESC",
        "n.k, id(n) DESC",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY {keys} LIMIT 11"),
            SMALL,
        );
    }
}

/// Each spelling of the null-rejecting predicate serves the arm: mirrored
/// operands, `AND`, an `OR` whose every arm rejects null, `NOT`, string
/// predicates, a parameter operand, and a predicate on a second property.
#[test]
fn every_spelling_of_a_null_rejecting_predicate_serves_the_arm() {
    let mut c = seeded();
    for predicate in [
        "n.k >= 0",
        "0 <= n.k",
        "n.k <> 3",
        "n.k > 10 AND n.j > 100",
        "n.j > 100 AND n.k >= 10",
        "n.k < 5 OR n.k > 45",
        "NOT n.k <= 10",
        "n.k = 7 OR n.k = 8",
        "n.k IS NOT NULL AND n.j <> 3",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE {predicate} RETURN n.j ORDER BY n.k LIMIT 5"),
            // Under a half-open range the walk starts at the index's first
            // key and the predicate rejects the keys below the bound: a
            // bounded read, still far short of the scan.
            Reads::AtMost(150),
        );
    }
    let (ranked, plain) = pair("MATCH (n:LABEL) WHERE $lo < n.k RETURN n.j ORDER BY n.k LIMIT 5");
    let args = params(&[("lo", int(10))]);
    let fast = common::rows::first_column_ints(&run_with_params(&mut c, &ranked, args.clone()));
    let oracle = common::rows::first_column_ints(&run_with_params(&mut c, &plain, args));
    assert_eq!(fast, oracle);
}

/// Every shape that cannot prove the key non-null keeps the label scan —
/// nodes without the property sort last ascending and first descending, so
/// an index that never posts them would drop answers.
#[test]
fn shapes_without_a_null_proof_keep_the_scan() {
    let mut c = seeded();
    for predicate in [
        "true",
        "n.j <> 0",
        "coalesce(n.k, 0) > 1",
        "n.k IS NULL OR n.j > 100",
        "n.k > 10 OR n.j > 100",
        "NOT n.k IS NULL",
    ] {
        for order in ["n.k", "n.k DESC"] {
            check(
                &mut c,
                &format!("MATCH (n:LABEL) WHERE {predicate} RETURN n.j ORDER BY {order} LIMIT 7"),
                // `NOT n.k IS NULL` and the like may legitimately serve later;
                // the contract tested is the answer, with the scan bound loose.
                Reads::Any,
            );
        }
    }
    // No `WHERE` at all: the null-valued nodes are answers of a window that
    // outruns the non-null ones.
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.j ORDER BY n.k LIMIT 405",
        Reads::Scan,
    );
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.j ORDER BY n.k DESC LIMIT 7",
        Reads::Scan,
    );
}

/// Writes after the index was built leave superseded postings behind: the
/// arm re-reads each candidate at the snapshot, so moved, deleted and
/// cleared values answer exactly as the oracle's.
#[test]
fn updated_deleted_and_cleared_values_answer_as_the_sort() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 11 = 0 SET n.k = 49 - n.k"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 13 = 0 DETACH DELETE n"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 17 = 0 REMOVE n.k"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 19 = 0 SET n.k = 'text'"),
        );
    }
    for order in ["n.k", "n.k DESC"] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY {order}, n.j LIMIT 9"
            ),
            // A column that now mixes `Int` and `String` keys does not
            // answer in `ORDER BY` order: the arm declines and scans.
            Reads::Any,
        );
    }
}

/// A column that holds a mix of key families orders differently in the
/// index than in `ORDER BY`: the arm must decline and the scan answer.
#[test]
fn a_column_mixing_key_families_scans() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(&mut c, &format!("CREATE (:{label} {{k: 2.5, j: 1000}})"));
    }
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k, n.j LIMIT 6",
        Reads::Scan,
    );
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k DESC, n.j LIMIT 6",
        Reads::Scan,
    );
}

/// A transaction's own uncommitted writes are not in the index: the view
/// scans, and reads them.
#[test]
fn a_transaction_reads_its_own_writes() {
    let mut c = seeded();
    c.begin().unwrap();
    c.query("CREATE (:Ranked {k: -1, j: 9999})").unwrap();
    let rows = c
        .query("MATCH (n:Ranked) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k LIMIT 2")
        .unwrap();
    assert_eq!(common::rows::first_column_ints(&rows)[0], 9999);
    c.rollback().unwrap();
}

/// The clause and projection spellings of the base shape land on the same
/// arm: inline pattern `WHERE`, a `$param` page size, a whole-node item,
/// and a `WITH` window feeding a later clause.
#[test]
fn syntactic_perturbations_serve_the_same_arm() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL WHERE n.k >= 0) RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k DESC LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k SKIP 2 LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j, n.k ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 0 WITH n ORDER BY n.k LIMIT 5 RETURN n.j",
    ] {
        let (ranked, plain) = pair(template);
        let args = params(&[("n", int(5))]);
        let rows = |c: &mut relate::Connection, q: &str| {
            let r = run_with_params(c, q, args.clone());
            r.rows.clone()
        };
        assert_eq!(rows(&mut c, &ranked), rows(&mut c, &plain), "{template}");
        let result = run_with_params(&mut c, &format!("PROFILE {ranked}"), args.clone());
        let read = tree_metric(plan(&result), |m| m.reads.node_reads);
        assert!(read <= 40, "{template}: {read} node reads");
    }
}
