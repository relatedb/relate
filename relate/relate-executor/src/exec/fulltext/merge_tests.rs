//! The merge rank's work pins: the PROFILE figures (`postings_read`,
//! `docs_scored`) every clause shape reports, derived by hand from the
//! fixture below. The answers themselves — ids, order, bit-identical
//! scores — are pinned against the per-document walk in `rank_tests`.

use super::corpus::CorpusMemo;
use super::merge::HEAP_FROM;
use super::{rank, resolve_analyzers, take_docs_scored};
use crate::exec::candidates::TopWindow;
use crate::exec::profiling::fulltext_scan_counters;
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;
use crate::overlay::ExecGraph;

/// `(postings_read, docs_scored)` of one scan over the index.
fn work_of(graph: &ExecGraph<'_>, index: &str, query: &str) -> (u64, u64) {
    let memo = CorpusMemo::new(graph);
    let scan = resolve_analyzers(graph, index, None).unwrap();
    let _ = take_docs_scored();
    rank(&memo, graph, &scan, query, TopWindow::new(0, 100), &[]).unwrap();
    let counters = fulltext_scan_counters();
    let _ = take_docs_scored();
    (counters.postings_read, counters.docs_scored)
}

#[test]
fn every_clause_shape_reports_its_documented_work() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE FULLTEXT INDEX wk FOR (d:W) ON EACH [d.text]").unwrap();
    // Documents 0..=5. Postings: alpha {0, 1}, beta {0, 2}, gamma {3},
    // alphabet {4}, alphas {5}.
    exec_autocommit(
        &g,
        "CREATE (:W {text: 'alpha beta'}), (:W {text: 'alpha'}), (:W {text: 'beta'}), \
         (:W {text: 'gamma'}), (:W {text: 'alphabet'}), (:W {text: 'alphas'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    // Each clause reads the documents it matches; a document is scored once
    // the boolean algebra admits it.
    for (query, expected) in [
        // OR terms: df(alpha) + df(beta) read, the union of three scored.
        ("alpha beta", (4, 3)),
        // A repeated term is read once per clause and scores each document once.
        ("alpha alpha", (4, 2)),
        ("zzqxv", (0, 0)),
        ("alpha OR zzqxv", (2, 2)),
        // MUST: the intersection only.
        ("alpha AND beta", (4, 1)),
        // A MUST beside a SHOULD: the SHOULD is read, never admits.
        ("alpha AND beta gamma", (5, 1)),
        // MUST NOT subtracts; a lone MUST NOT admits nothing.
        ("alpha NOT beta", (4, 1)),
        ("NOT alpha", (2, 0)),
        // A boost changes the score, never the work.
        ("alpha^2 beta", (4, 3)),
        // Wildcard: the union of alpha, alphabet and alphas documents.
        ("alph*", (4, 4)),
        ("alph* AND beta", (6, 1)),
        // Fuzzy: alpha and its one-edit neighbour alphas.
        ("alpha~1", (3, 3)),
        // Phrase: only the document where the terms are adjacent.
        ("\"alpha beta\"", (1, 1)),
        ("\"beta alpha\"", (0, 0)),
        // Grouping parentheses and +/-/! modifiers: same leaf-read & admit work.
        ("alpha AND (missing OR absent)", (0, 0)),
        ("alpha AND (beta AND absent)", (0, 0)),
        ("alpha AND (missing OR (absent AND gamma))", (0, 0)),
        ("alpha AND (beta OR absent)", (4, 1)),
        ("alpha OR (missing AND absent)", (2, 2)),
        ("alpha AND (+beta -absent)", (4, 1)),
        ("alpha AND (\"beta alpha\" OR absent)", (0, 0)),
        ("(alpha OR beta) AND gamma", (5, 0)),
        ("(alpha OR gamma) AND beta", (5, 1)),
        ("+alpha -beta", (4, 1)),
        ("+alpha !beta", (4, 1)),
        ("+(alpha beta) -beta", (6, 1)),
        ("-(alpha OR beta)", (4, 0)),
    ] {
        assert_eq!(work_of(&graph, "wk", query), expected, "{query:?}");
    }
}

/// The scan-frontier path (`< HEAP_FROM` cursors) and the heap-indexed
/// frontier path (`>= HEAP_FROM` cursors) must produce identical document ids
/// and bit-identical scores on overlapping posting lists.
#[test]
fn scan_and_heap_frontiers_agree_across_the_cursor_threshold() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE FULLTEXT INDEX fh FOR (d:H) ON EACH [d.text]").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:H {text: 'alpha gamma'}), (:H {text: 'alpha beta delta'}), \
         (:H {text: 'beta gamma'}), (:H {text: 'beta delta'}), \
         (:H {text: 'alpha beta gamma delta'}), (:H {text: 'gamma'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "fh", None).unwrap();

    let bits = |query: &str| -> Vec<(i64, u64)> {
        rank(&memo, &graph, &scan, query, TopWindow::new(0, 100), &[])
            .unwrap()
            .into_iter()
            .map(|(id, score)| (id, score.to_bits()))
            .collect()
    };

    // Derive cursor counts on both sides of `HEAP_FROM`: 4 live cursors take
    // the linear scan path, and adding `pad_groups * 4` zero-boosted `Should`
    // clauses beside `Must` groups crosses `HEAP_FROM` onto the heap-indexed
    // path without altering admission or score bits.
    let base = "+(alpha OR beta)^2 +(gamma OR delta)";
    let base_cursors = 4;
    let pad_groups = HEAP_FROM.div_ceil(4);
    assert!(base_cursors < HEAP_FROM);
    assert!(base_cursors + pad_groups * 4 >= HEAP_FROM);
    let padding = " alpha^0 beta^0 gamma^0 delta^0".repeat(pad_groups);
    let heap_query = format!("{base}{padding}");

    let scan_rows = bits(base);
    let heap_rows = bits(&heap_query);
    assert_eq!(scan_rows.len(), 5);
    assert_eq!(scan_rows, heap_rows);
}
