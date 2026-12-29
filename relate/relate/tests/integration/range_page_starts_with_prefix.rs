#![forbid(unsafe_code)]
//! An ascending `ORDER BY n.s … LIMIT` page under `n.s STARTS WITH 'p'`
//! starts at the prefix instead of walking the index from its first key
//! (GitHub #2223): the prefix is an inclusive lower bound on the order key,
//! and the `STARTS WITH` predicate stays a residual filter above the walk.
//!
//! Every shape is checked against an unindexed twin (the sort oracle), so
//! the node-read drop can never trade an answer for speed. The declined
//! shapes — a descending page, a non-ordered key, a non-text column — must
//! answer exactly as the oracle still.

use crate::common;

use common::plan::{assert_scan_free, find_executed_nodes_where, plan, tree_metric};
use common::rows::{column_strings, run, run_with_params};
use common::values::{params, string};

/// Distinct `code` values per label: `code10001` … `code14096`.
const BASE: u64 = 4096;

/// Values the generated range does not cover — a prefix that is a whole key,
/// a prefix whose successor overflows the last scalar, unicode above ASCII,
/// and the empty string (the smallest String key).
const SPECIALS: &[(&str, i64)] = &[
    ("Zürich", -1),
    ("Ünïcode", -2),
    ("\u{10FFFF}tail", -3),
    ("\u{10FFFF}", -4),
    ("exactprefix", -5),
    ("", -6),
];

/// `Codes` carries a RANGE index on `s`; `CodesPlain` holds the same rows with
/// none (the differential oracle). `Num`/`NumPlain` are the integer twin, for
/// a `STARTS WITH` predicate that can never match an integer column. Both
/// labels carry a node whose `s`/`v` is null (excluded by the predicate, so
/// the ordered walk never needs it).
fn seeded() -> relate::Connection {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE RANGE INDEX begins_s FOR (n:Codes) ON (n.s)");
    run(&mut c, "CREATE RANGE INDEX begins_v FOR (n:Num) ON (n.v)");
    for label in ["Codes", "CodesPlain"] {
        run(
            &mut c,
            &format!(
                "UNWIND range(1, {BASE}) AS i \
                 CREATE (:{label} {{s: 'code' + toString(10000 + i), j: i}})"
            ),
        );
        for (s, j) in SPECIALS {
            run(&mut c, &format!("CREATE (:{label} {{s: '{s}', j: {j}}})"));
        }
        run(&mut c, &format!("CREATE (:{label} {{j: -7}})"));
    }
    for label in ["Num", "NumPlain"] {
        run(
            &mut c,
            &format!("UNWIND range(1, 50) AS i CREATE (:{label} {{v: i, j: i}})"),
        );
        run(&mut c, &format!("CREATE (:{label} {{j: -1}})"));
    }
    c
}

fn pair(template: &str) -> (String, String) {
    (
        template.replace("LABEL", "Codes"),
        template.replace("LABEL", "CodesPlain"),
    )
}

/// Whether a PROFILE tree served exactly one ordered range-index seek and no
/// label scan — the plan shape every accepted spelling must land on.
fn asserts_ordered_index_arm(result: &relate::QueryResult, context: &str) {
    let tree = plan(result);
    let seeks = find_executed_nodes_where(tree, |n| n.operator == "NodeIndexSeekByRange");
    assert_eq!(seeks.len(), 1, "{context}: one ordered index seek expected");
    assert_scan_free(tree, context);
}

fn reads_with_params(
    c: &mut relate::Connection,
    query: &str,
    args: std::collections::BTreeMap<String, relate::Value>,
) -> u64 {
    let result = run_with_params(c, &format!("PROFILE {query}"), args);
    tree_metric(plan(&result), |m| m.reads.node_reads)
}

/// Every spelling of the prefix page answers the sort ORACLE's rows and reads
/// only a page's worth: the clause `WHERE` literal, the explicit lower bound
/// beside the prefix, the inline pattern `WHERE`, and a `$param` prefix all
/// land on the same ordered range-index operator.
#[test]
fn every_spelling_starts_the_page_at_the_prefix() {
    let mut c = seeded();
    let args = params(&[("p", string("code1409"))]);
    for template in [
        "MATCH (n:LABEL) WHERE n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s >= 'code1409' AND n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL WHERE n.s STARTS WITH 'code1409') RETURN n.s ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s STARTS WITH $p RETURN n.s ORDER BY n.s LIMIT 5",
    ] {
        let (ranked, plain) = pair(template);
        let fast = run_with_params(&mut c, &ranked, args.clone()).rows;
        let oracle = run_with_params(&mut c, &plain, args.clone()).rows;
        assert_eq!(fast, oracle, "{template}");
        let profiled = run_with_params(&mut c, &format!("PROFILE {ranked}"), args.clone());
        asserts_ordered_index_arm(&profiled, template);
        let read = tree_metric(plan(&profiled), |m| m.reads.node_reads);
        assert!(read <= 8, "{template}: {read} node reads, wanted ≤ 8");
    }
}

/// The prefix replaces the full index walk (4 091 reads on the reporter's
/// fixture) with a page: `STARTS WITH 'code1409'` matches seven keys, and a
/// `LIMIT 2` page reads two.
#[test]
fn a_prefix_page_reads_a_page_not_the_index() {
    let mut c = seeded();
    let small = reads_with_params(
        &mut c,
        "MATCH (n:Codes) WHERE n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.s LIMIT 2",
        params(&[]),
    );
    assert!(small <= 2, "{small} node reads for a LIMIT 2 prefix page");
    // The explicit bound and the derived one read the same page.
    let explicit = reads_with_params(
        &mut c,
        "MATCH (n:Codes) WHERE n.s >= 'code1409' AND n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.s LIMIT 2",
        params(&[]),
    );
    assert_eq!(small, explicit);
}

/// Prefixes over the generated corpus — mid-corpus, whole-column, a whole-key
/// prefix, the empty prefix, an absent prefix, ASCII, unicode, and the last
/// scalar (whose successor overflows) — answer exactly as the sort does, at
/// every page shape.
#[test]
fn prefixes_match_the_sort_with_paging() {
    let mut c = seeded();
    for prefix in [
        "code1409",
        "code1",
        "code",
        "code14090",
        "exactprefix",
        "",
        "zzz-absent",
        "Z",
        "Ü",
    ] {
        for page in ["LIMIT 2", "LIMIT 5", "SKIP 3 LIMIT 4", "SKIP 100 LIMIT 5"] {
            let template = format!(
                "MATCH (n:LABEL) WHERE n.s STARTS WITH '{prefix}' RETURN n.s ORDER BY n.s {page}"
            );
            let (ranked, plain) = pair(&template);
            let fast = column_strings(&mut c, &ranked);
            let oracle = column_strings(&mut c, &plain);
            assert_eq!(fast, oracle, "{template}");
        }
    }
    // A prefix parameter whose successor overflows the last scalar still
    // bounds the walk (the lower start needs no successor).
    let args = params(&[("p", string("\u{10FFFF}"))]);
    let query = "MATCH (n:Codes) WHERE n.s STARTS WITH $p RETURN n.s ORDER BY n.s LIMIT 5";
    let oracle = "MATCH (n:CodesPlain) WHERE n.s STARTS WITH $p RETURN n.s ORDER BY n.s LIMIT 5";
    let fast = run_with_params(&mut c, query, args.clone()).rows;
    let plain = run_with_params(&mut c, oracle, args.clone()).rows;
    assert_eq!(fast, plain, "{query}");
    assert_eq!(fast.len(), 2, "the exact key and its taller sibling match");
    let read = reads_with_params(&mut c, query, args);
    assert!(read <= 4, "{query}: {read} node reads");
}

/// A compound `WHERE` combines the prefix start with a tighter comparison
/// bound, and an upper bound that cannot move an ascending start stays a
/// residual filter while the prefix still seeds the page.
#[test]
fn compound_bounds_combine_with_the_prefix() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL) WHERE n.s >= 'code14092' AND n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s STARTS WITH 'code1409' AND n.s <= 'code14094' RETURN n.s ORDER BY n.s LIMIT 5",
    ] {
        let (ranked, plain) = pair(template);
        let fast = column_strings(&mut c, &ranked);
        let oracle = column_strings(&mut c, &plain);
        assert_eq!(fast, oracle, "{template}");
        let read = reads_with_params(&mut c, &ranked, params(&[]));
        assert!(read <= 8, "{template}: {read} node reads");
    }
}

/// A descending page does not start at the prefix (the prefix is the LOW end,
/// the walk starts at the HIGH one), so it walks from the index's top as
/// before — and answers the sort exactly. A prefix whose matches sit far
/// below the top is the distinguishing case: a wrong low-end start would drop
/// the real matches, and a full walk reads thousands of keys to reach them.
#[test]
fn a_descending_page_declines_the_prefix_start() {
    let mut c = seeded();
    let template =
        "MATCH (n:LABEL) WHERE n.s STARTS WITH 'code10' RETURN n.s ORDER BY n.s DESC LIMIT 5";
    let (ranked, plain) = pair(template);
    let fast = column_strings(&mut c, &ranked);
    let oracle = column_strings(&mut c, &plain);
    assert_eq!(fast, oracle, "{template}");
    assert_eq!(fast.len(), 5);
    let read = reads_with_params(&mut c, &ranked, params(&[]));
    assert!(
        read >= 3000,
        "{template}: {read} node reads — the descending walk must not start at the low prefix end"
    );
}

/// A page ordered by a key with no index scans, and a `STARTS WITH` over an
/// integer column (which never matches) answers nothing — both exactly as the
/// oracle, never a truncated or mis-seeked page.
#[test]
fn non_ordered_and_non_text_keys_answer_the_oracle() {
    let mut c = seeded();
    // ORDER BY a non-indexed key: no ordered arm, the label scan sorts.
    let ordered_elsewhere =
        "MATCH (n:LABEL) WHERE n.s STARTS WITH 'code1409' RETURN n.s ORDER BY n.j LIMIT 5";
    let (ranked, plain) = pair(ordered_elsewhere);
    let fast = column_strings(&mut c, &ranked);
    let oracle = column_strings(&mut c, &plain);
    assert_eq!(fast, oracle, "{ordered_elsewhere}");

    // STARTS WITH over an integer RANGE index: the String prefix is the wrong
    // key family, so the arm walks from the index end and the predicate
    // rejects every integer. The answer is empty either way.
    for prefix in ["1", "4", "9"] {
        let q = format!(
            "MATCH (n:Num) WHERE n.v STARTS WITH '{prefix}' RETURN n.v ORDER BY n.v LIMIT 5"
        );
        let oracle_q = format!(
            "MATCH (n:NumPlain) WHERE n.v STARTS WITH '{prefix}' RETURN n.v ORDER BY n.v LIMIT 5"
        );
        let fast = run_with_params(&mut c, &q, params(&[])).rows;
        let plain = run_with_params(&mut c, &oracle_q, params(&[])).rows;
        assert!(
            fast.is_empty(),
            "{q}: an integer never starts with a string"
        );
        assert_eq!(fast, plain, "{q}");
    }
}
