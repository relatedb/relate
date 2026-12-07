//! ADR-0808 at the connection surface: on a 31-page cyclic wiki, every
//! shortest-path spelling of one predicate — plain quantified
//! relationship, parenthesized group, element-inline `WHERE`, group-level
//! `WHERE` (head, tail, relationship, multi-conjunct, cross-element,
//! `OR`/`NOT`/mirrored/two-property, `$param`, reversed direction) — runs
//! the shortest-route search within the time budget, reports
//! `ShortestRoute` in `PROFILE`, and answers one set of rows. On a 9-page
//! wiki, where trail enumeration stays small, those rows are also the
//! per-row walker's for the same predicate carrying a deferred conjunct
//! (ADR-0754), which keeps it on the walker.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::common;

use common::plan::{plan, rung, served};
use common::wire_arg;
use relate::Value;

const BUDGET: Duration = Duration::from_secs(10);

fn slug(i: usize) -> String {
    if i == 0 {
        "home".into()
    } else {
        format!("p{i}")
    }
}

/// A ring of `nav` links, a `ref` back-link on every third page and a
/// seven-page `ref` skip on every fifth: cyclic in both directions, with
/// weight-0 links, archived pages and depths 0–3 for the predicates to cut.
fn wiki(pages: usize) -> relate::Connection {
    let mut c = common::connection();
    let statuses = ["live", "draft", "archived"];
    let mut parts: Vec<String> = (0..pages)
        .map(|i| {
            format!(
                "(n{i}:Page {{slug: '{}', status: '{}', depth: {}}})",
                slug(i),
                statuses[i % 3],
                i % 4
            )
        })
        .collect();
    let mut link = |from: usize, to: usize, kind: &str, weight: usize| {
        parts.push(format!(
            "(n{from})-[:LINKS {{kind: '{kind}', weight: {weight}}}]->(n{to})"
        ));
    };
    for i in 0..pages {
        link(i, (i + 1) % pages, "nav", i % 5);
        if i % 3 == 0 {
            link((i + 1) % pages, i, "ref", (i + 2) % 5);
        }
        if i % 5 == 0 {
            link(i, (i + 7) % pages, "ref", 3);
        }
    }
    common::run(&mut c, &format!("CREATE {}", parts.join(", ")));
    c
}

#[derive(Clone, Copy)]
enum Anchor {
    Pair(&'static str),
    Fan,
    Loop,
}

impl Anchor {
    fn end(self, var: &str) -> String {
        match self {
            Anchor::Pair(target) => format!("({var}:Page {{slug: '{target}'}})"),
            Anchor::Fan => format!("({var}:Page)"),
            Anchor::Loop if var == "b" => "(a)".into(),
            Anchor::Loop => format!("({var}:Page {{slug: 'home'}})"),
        }
    }
}

const START: &str = "(a:Page {slug: 'home'})";

/// A selector, and whether its rows must list each path to stay distinct.
struct Selector {
    spelling: &'static str,
    lists_paths: bool,
}

const SELECTORS: [Selector; 5] = [
    Selector {
        spelling: "SHORTEST 1",
        lists_paths: false,
    },
    Selector {
        spelling: "ANY SHORTEST",
        lists_paths: false,
    },
    Selector {
        spelling: "ALL SHORTEST",
        lists_paths: true,
    },
    Selector {
        spelling: "SHORTEST 3",
        lists_paths: false,
    },
    Selector {
        spelling: "SHORTEST 2 GROUPS",
        lists_paths: true,
    },
];

const QUANTIFIERS: [&str; 2] = ["+", "{0,}"];

/// One predicate: the walker oracle's group (`{d}` takes the deferred
/// conjunct) and the routed spellings, `{a}`/`{b}`/`{q}` the start, end
/// and quantifier; a reversed spelling lists its path end-first.
struct Case {
    name: &'static str,
    oracle: &'static str,
    routed: &'static [(&'static str, bool)],
}

const CASES: &[Case] = &[
    Case {
        name: "plain",
        oracle: "((x)-[r:LINKS]-(y) WHERE {d})",
        routed: &[
            ("{a}-[:LINKS]-{q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y)){q}{b}", false),
        ],
    },
    Case {
        name: "head",
        oracle: "((x)-[r:LINKS]-(y) WHERE x.status <> 'archived' AND {d})",
        routed: &[
            (
                "{a}((x WHERE x.status <> 'archived')-[r:LINKS]-(y)){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE x.status <> 'archived'){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE NOT x.status = 'archived'){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE 'archived' <> x.status){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "tail",
        oracle: "((x)-[r:LINKS]-(y) WHERE y.depth < 3 AND {d})",
        routed: &[
            ("{a}((x)-[r:LINKS]-(y WHERE y.depth < 3)){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE y.depth < 3){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE 3 > y.depth){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE NOT y.depth >= 3){q}{b}", false),
        ],
    },
    Case {
        name: "rel",
        oracle: "((x)-[r:LINKS]-(y) WHERE r.weight > 0 AND {d})",
        routed: &[
            ("{a}((x)-[r:LINKS WHERE r.weight > 0]-(y)){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE r.weight > 0){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE 0 < r.weight){q}{b}", false),
            ("{a}((x)-[r:LINKS]-(y) WHERE r.weight > $w){q}{b}", false),
        ],
    },
    Case {
        name: "rel-or",
        oracle: "((x)-[r:LINKS]-(y) WHERE (r.kind = 'nav' OR r.weight > 2) AND {d})",
        routed: &[
            (
                "{a}((x)-[r:LINKS WHERE r.kind = 'nav' OR r.weight > 2]-(y)){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE r.kind = 'nav' OR r.weight > 2){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "head-two-props",
        oracle: "((x)-[r:LINKS]-(y) WHERE x.status <> 'archived' AND x.depth < 3 AND {d})",
        routed: &[
            (
                "{a}((x WHERE x.status <> 'archived' AND x.depth < 3)-[r:LINKS]-(y)){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE x.status <> 'archived' AND x.depth < 3){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "multi-conjunct",
        oracle: "((x)-[r:LINKS]-(y) WHERE x.status <> 'archived' AND r.weight > 0 \
                 AND y.depth < 3 AND {d})",
        routed: &[
            (
                "{a}((x WHERE x.status <> 'archived')-[r:LINKS WHERE r.weight > 0]-\
                 (y WHERE y.depth < 3)){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE x.status <> 'archived' AND r.weight > 0 \
                 AND y.depth < 3){q}{b}",
                false,
            ),
            (
                "{a}((x WHERE x.status <> 'archived')-[r:LINKS]-(y) \
                 WHERE r.weight > 0 AND y.depth < 3){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "cross",
        oracle: "((x)-[r:LINKS]-(y) WHERE x.depth <= y.depth + 1 AND {d})",
        routed: &[
            (
                "{a}((x)-[r:LINKS]-(y) WHERE x.depth <= y.depth + 1){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE y.depth + 1 >= x.depth){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "cross-or",
        oracle: "((x)-[r:LINKS]-(y) WHERE (x.status = 'live' OR y.depth = 0) AND {d})",
        routed: &[
            (
                "{a}((x)-[r:LINKS]-(y) WHERE x.status = 'live' OR y.depth = 0){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]-(y) WHERE NOT (x.status <> 'live' AND y.depth <> 0)){q}{b}",
                false,
            ),
        ],
    },
    Case {
        name: "directed-head",
        oracle: "((x)-[r:LINKS]->(y) WHERE x.status <> 'archived' AND {d})",
        routed: &[
            (
                "{a}((x WHERE x.status <> 'archived')-[r:LINKS]->(y)){q}{b}",
                false,
            ),
            (
                "{a}((x)-[r:LINKS]->(y) WHERE x.status <> 'archived'){q}{b}",
                false,
            ),
            (
                "{b}((y)<-[r:LINKS]-(x) WHERE x.status <> 'archived'){q}{a}",
                true,
            ),
        ],
    },
    Case {
        name: "directed-cross",
        oracle: "((x)-[r:LINKS]->(y) WHERE x.depth <= y.depth AND r.weight >= 1 AND {d})",
        routed: &[
            (
                "{a}((x)-[r:LINKS]->(y) WHERE x.depth <= y.depth AND r.weight >= 1){q}{b}",
                false,
            ),
            (
                "{b}((y)<-[r:LINKS]-(x) WHERE y.depth >= x.depth AND $w < r.weight){q}{a}",
                true,
            ),
        ],
    },
];

const DEFERRED: &str = "z.depth >= 0";

fn statement(selector: &Selector, pattern: &str, reversed: bool) -> String {
    let nodes = if reversed {
        "reverse(nodes(p))"
    } else {
        "nodes(p)"
    };
    let paths = if selector.lists_paths { ", ns" } else { "" };
    let selector = selector.spelling;
    format!(
        "PROFILE MATCH p = {selector} {pattern} \
         WITH [n IN {nodes} | n.slug] AS ns \
         RETURN ns[0] AS s, ns[size(ns) - 1] AS t, size(ns) - 1 AS l{paths}"
    )
}

fn params() -> BTreeMap<String, Value> {
    common::params(&[("w", Value::Int(0))])
}

/// Runs `query`, holding it to the time budget, and returns its rows in
/// canonical order with the clause's served rung.
fn answer(c: &mut relate::Connection, query: &str) -> (Vec<String>, relate::PlanNode) {
    let started = Instant::now();
    let result = common::run_with_params(c, query, params());
    let took = started.elapsed();
    assert!(took < BUDGET, "{query} took {took:?}");
    let mut rows: Vec<String> = result.rows.iter().map(|row| format!("{row:?}")).collect();
    rows.sort();
    let node = served(plan(&result))
        .unwrap_or_else(|| panic!("a rung served the MATCH clause: {query}"))
        .clone();
    (rows, node)
}

/// Every routed spelling of every case on the `pages`-page wiki answers
/// the same rows and reports `ShortestRoute`; with `oracle`, those rows are
/// also the walker's for the deferred spelling, which reports `Walker`.
fn assert_parity(pages: usize, anchor: Anchor, oracle: bool) {
    let mut c = wiki(pages);
    let mut nonempty = 0;
    for selector in &SELECTORS {
        for q in QUANTIFIERS {
            for case in CASES {
                let mut want = None;
                if oracle {
                    let group = case.oracle.replace("{d}", DEFERRED);
                    let pattern = format!("{START}{group}{q}{}", anchor.end("z"));
                    let (rows, node) = answer(&mut c, &statement(selector, &pattern, false));
                    assert_eq!(
                        rung(&node),
                        Some(relate::KernelRung::Walker),
                        "{} {} {q}: the deferred oracle stays on the walker",
                        case.name,
                        selector.spelling
                    );
                    want = Some(rows);
                }
                for (template, reversed) in case.routed {
                    let pattern = template
                        .replace("{a}", START)
                        .replace("{b}", &anchor.end("b"))
                        .replace("{q}", q);
                    let query = statement(selector, &pattern, *reversed);
                    let (got, node) = answer(&mut c, &query);
                    assert_eq!(
                        &got,
                        want.get_or_insert_with(|| got.clone()),
                        "{} parity: {query}",
                        case.name
                    );
                    assert_eq!(
                        rung(&node),
                        Some(relate::KernelRung::ShortestRoute),
                        "routed: {query}"
                    );
                    assert_eq!(
                        wire_arg(&node, "KernelRung"),
                        Some(Value::String("shortest-route".into())),
                        "wire rung: {query}"
                    );
                }
                nonempty += usize::from(want.is_some_and(|rows| !rows.is_empty()));
            }
        }
    }
    assert!(nonempty > CASES.len(), "the cases answer rows");
}

#[test]
fn wiki_pair_spellings_route_to_one_answer() {
    assert_parity(31, Anchor::Pair("p17"), false);
}

#[test]
fn wiki_fan_spellings_route_to_one_answer() {
    assert_parity(31, Anchor::Fan, false);
}

#[test]
fn wiki_loop_spellings_route_to_one_answer() {
    assert_parity(31, Anchor::Loop, false);
}

#[test]
fn small_wiki_pair_spellings_match_the_walker() {
    assert_parity(9, Anchor::Pair("p5"), true);
}

#[test]
fn small_wiki_fan_spellings_match_the_walker() {
    assert_parity(9, Anchor::Fan, true);
}

#[test]
fn small_wiki_loop_spellings_match_the_walker() {
    assert_parity(9, Anchor::Loop, true);
}

#[test]
fn the_plain_shortest_routes_are_the_expected_ones() {
    let mut c = wiki(31);
    let hops = |c: &mut relate::Connection, end: &str| {
        common::count(
            c,
            &format!("MATCH p = ANY SHORTEST {START}-[:LINKS]-+{end} RETURN length(p) AS l"),
        )
    };
    assert_eq!(hops(&mut c, "(b:Page {slug: 'p17'})"), 5);
    assert_eq!(hops(&mut c, "(a)"), 2);
}
