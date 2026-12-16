//! Pattern ordering for selective path patterns (`shortestPath()`,
//! `allShortestPaths()`, and keyword selective selectors under
//! `REPEATABLE ELEMENTS`): constraining non-selective sibling patterns run
//! ahead of selective patterns so endpoint bindings and filters apply before
//! the shortest-path search executes (REL8-3646), while unrelated disconnected
//! siblings do not jump ahead of a connected selective search.

use relate_test_support::shortest_path_order::SHORTEST_PATH_ORDER_PERTURBATIONS;

use super::*;

#[derive(Debug, PartialEq, Eq)]
struct PatternSummary {
    selective: bool,
    node_vars: Vec<Option<String>>,
}

fn pattern_summary(patterns: &[PathPattern]) -> Vec<PatternSummary> {
    patterns
        .iter()
        .map(|p| PatternSummary {
            selective: p.has_selective_selector(),
            node_vars: p
                .nodes
                .iter()
                .map(|n| n.variable.as_ref().map(|v| v.to_string()))
                .collect(),
        })
        .collect()
}

fn named(vars: &[&str]) -> Vec<Option<String>> {
    vars.iter().map(|v| Some((*v).to_string())).collect()
}

fn plain(vars: &[&str]) -> PatternSummary {
    PatternSummary {
        selective: false,
        node_vars: named(vars),
    }
}

fn selective_over(vars: &[&str]) -> PatternSummary {
    PatternSummary {
        selective: true,
        node_vars: named(vars),
    }
}

#[test]
fn shortest_path_waits_for_all_sibling_endpoint_patterns() {
    for case in SHORTEST_PATH_ORDER_PERTURBATIONS {
        let patterns = patterns_of(case.cypher, &NoPatternStats);
        let summary = pattern_summary(&patterns);
        let (last, siblings) = summary
            .split_last()
            .unwrap_or_else(|| panic!("{}: expected non-empty pattern list", case.cypher));
        assert!(
            siblings.len() >= 2 && siblings.iter().all(|p| !p.selective) && last.selective,
            "{}: selective pattern must follow all constraining sibling patterns, got {summary:?}",
            case.cypher
        );
    }
}

#[test]
fn shortest_path_waits_for_prebound_constraining_siblings() {
    // Even when both `a` and `b` are prebound from an earlier MATCH, sibling
    // patterns that further constrain `a` or `b` run before `shortestPath`.
    let prebound = patterns_of_clause(
        "MATCH (a:Person), (b:Person) \
         MATCH p = shortestPath((a)-[:KNOWS*]-(b)), \
               (a)-[:WORKS_AT]->(c:Company {name: 'Acme'}), \
               (b)-[:WORKS_AT]->(d:Company {name: 'Beta'}) \
         RETURN p",
        1,
        &NoPatternStats,
    );
    let summary = pattern_summary(&prebound);
    assert_eq!(summary.len(), 3);
    assert!(!summary[0].selective && !summary[1].selective && summary[2].selective);
}

#[test]
fn inline_predicate_reading_shortest_path_var_still_runs_after_shortest_path() {
    let patterns = patterns_of(
        "MATCH p = shortestPath((a:Person {id: 1})-[:KNOWS*]-(b)), \
               (c:Note {len: length(p)}), \
               (b:Person {id: 2}) \
         RETURN p, c",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&patterns),
        vec![plain(&["b"]), selective_over(&["a", "b"]), plain(&["c"])],
        "endpoint `(b)` runs before `shortestPath`, while `(c:Note {{len: length(p)}})` waits for `p`"
    );
}

#[test]
fn unrelated_disconnected_sibling_does_not_jump_ahead_of_connected_shortest_path() {
    let single_anchor = patterns_of(
        "MATCH (a:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(b)), (x:Other) RETURN p, x",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&single_anchor),
        vec![plain(&["a"]), selective_over(&["a", "b"]), plain(&["x"])],
        "connected `p` must run before unrelated cartesian `(x:Other)`"
    );

    let pair_anchor = patterns_of(
        "MATCH (a:Person {id: 1}), (b:Person {id: 2}), p = shortestPath((a)-[:KNOWS*]-(b)), (x:Other) RETURN p, x",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&pair_anchor),
        vec![
            plain(&["a"]),
            plain(&["b"]),
            selective_over(&["a", "b"]),
            plain(&["x"]),
        ],
        "both endpoints `(a)` and `(b)` bind before `p`, and `p` runs before unrelated `(x:Other)`"
    );
}

#[test]
fn multiple_shortest_paths_run_as_soon_as_their_own_endpoints_bind() {
    let patterns = patterns_of(
        "MATCH (a:Person {id: 1}), \
               p = shortestPath((a)-[:KNOWS*]-(b)), \
               (b:Person {id: 2}), \
               q = shortestPath((b)-[:KNOWS*]-(c)), \
               (c:Person {id: 3}) \
         RETURN p, q",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&patterns),
        vec![
            plain(&["a"]),
            plain(&["b"]),
            selective_over(&["a", "b"]),
            plain(&["c"]),
            selective_over(&["b", "c"]),
        ],
        "`p` runs once `(a)` and `(b)` are bound without multiplying by `(c)`, then `(c)` binds before `q`"
    );
}

#[test]
fn function_shortest_path_defers_for_where_inequality_sibling_while_keyword_selector_does_not() {
    // For `shortestPath()`, clause-level `WHERE` conjuncts feed `PairFilter`
    // (dropping same-node pairs before 51N23) and `PathFilter`, so a sibling
    // coupled via `b.score > c.score` must bind before the search.
    let function_form = patterns_of(
        "MATCH (a:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(b:Person)), (c:Big) \
         WHERE b.score > c.score RETURN p",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&function_form),
        vec![plain(&["a"]), plain(&["c"]), selective_over(&["a", "b"])],
        "`shortestPath()` must wait for `WHERE`-coupled `(c)` so `PairFilter` can evaluate `b.score > c.score`"
    );

    // Keyword selective selectors allow common end nodes and post-filter
    // clause `WHERE`, so an unselective `WHERE`-only sibling must not jump
    // ahead of an already-connected `ANY SHORTEST` search.
    let keyword_form = patterns_of(
        "MATCH REPEATABLE ELEMENTS (a:Person {id: 1}), \
               p = ANY SHORTEST (a)-[:KNOWS*1..5]-(b:Person), \
               (c:Big) \
         WHERE b.score > c.score RETURN p",
        &NoPatternStats,
    );
    assert_eq!(
        pattern_summary(&keyword_form),
        vec![plain(&["a"]), selective_over(&["a", "b"]), plain(&["c"])],
        "connected `ANY SHORTEST` must stay ahead of unselective `WHERE`-only `(c:Big)`"
    );
}
