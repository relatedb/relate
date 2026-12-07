//! The shared searches called directly: trails as relationship ids, the
//! pair search's dispatch, and the followable-pattern check.

use std::rc::Rc;

use relate_core::{NodeId, RelId};
use relate_front::parse_and_lower;
use relate_ir::{Clause, Direction, PatternElement};

use crate::exec::test_support::{build, Built};
use crate::graph::PeerHop;
use crate::overlay::ExecGraph;

use super::class_walk::ClassWalk;
use super::layered::Dag;
use super::pair::pair;
use super::test_support::{counting_expands, keeping, search, sorted};
use super::{
    followable, path_from_trail, InteriorAdmission, RelAdmission, Search, Step, StepAdmission,
};

#[test]
fn closed_finds_both_triangle_trails_and_self_loops() {
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(&[&[][..]; 3], &[(0, 1, "R"), (1, 2, "R"), (2, 0, "R")]);
    let view = ExecGraph::read(&g);
    let s = search(&view, Direction::Both, 8);
    assert_eq!(
        sorted(keeping(&s, true).closed(n[0]).unwrap()),
        sorted(vec![vec![r[0], r[1], r[2]], vec![r[2], r[1], r[0]]])
    );
    assert_eq!(s.closed(n[0]).unwrap().len(), 1);
    assert!(keeping(&search(&view, Direction::Both, 2), true)
        .closed(n[0])
        .unwrap()
        .is_empty());

    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(&[&[][..]; 2], &[(0, 1, "R"), (0, 0, "R"), (1, 0, "R")]);
    let view = ExecGraph::read(&g);
    let s = keeping(&search(&view, Direction::Outgoing, 8), true);
    assert_eq!(s.closed(n[0]).unwrap(), vec![vec![r[1]]]);
    assert_eq!(s.closed(n[1]).unwrap(), vec![vec![r[2], r[0]]]);
}

#[test]
fn dag_keeps_every_shortest_predecessor_only_for_all_paths() {
    // 0→1→3, 0→2→3, 3→4.
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(
        &[&[][..]; 5],
        &[
            (0, 1, "R"),
            (1, 3, "R"),
            (0, 2, "R"),
            (2, 3, "R"),
            (3, 4, "R"),
        ],
    );
    let view = ExecGraph::read(&g);
    let s = search(&view, Direction::Outgoing, 8);
    let (all, layers) = layers_of(&s, n[0], true);
    // Newest-first expansion (ADR-0203): node 0's out-chunk walks r[2]
    // (0→2) before r[0] (0→1), so the BFS order visits 2 before 1. The
    // layers arrive as they complete: the origin alone, then each depth.
    assert_eq!(
        layers,
        vec![vec![n[0]], vec![n[2], n[1]], vec![n[3]], vec![n[4]]]
    );
    assert_eq!(
        sorted(all.trails(&view, n[4]).unwrap()),
        vec![vec![r[0], r[1], r[4]], vec![r[2], r[3], r[4]]]
    );
    assert_eq!(all.trails(&view, n[0]).unwrap(), vec![Vec::<RelId>::new()]);
    let one = s.dag(n[0], |_, _| Ok(false)).unwrap();
    assert_eq!(one.trails(&view, n[4]).unwrap().len(), 1);
    let stopped = keeping(&s, true).dag(n[0], |id, _| Ok(id == n[3])).unwrap();
    assert_eq!(stopped.trails(&view, n[3]).unwrap().len(), 2);
    assert!(stopped.trails(&view, n[4]).unwrap().is_empty());
    let (_, shallow) = layers_of(&search(&view, Direction::Outgoing, 1), n[0], true);
    assert_eq!(shallow, vec![vec![n[0]], vec![n[2], n[1]]]);

    // A consumer that halts after the first layer stops the search there:
    // only the origin's two relationships were followed, nothing deeper.
    let mut seen = 0;
    let ((), expands) = counting_expands(|| {
        keeping(&s, true)
            .dag_layers(n[0], |_| {
                seen += 1;
                Ok(seen == 2)
            })
            .unwrap();
    });
    assert_eq!(seen, 2, "the origin layer, then the first depth");
    assert_eq!(expands, 2);
}

/// The layered search of `s` from `origin`, with every layer the consumer
/// was handed, in order: the origin alone, then each depth's new nodes.
fn layers_of(s: &Search<'_, '_>, origin: NodeId, all: bool) -> (Dag, Vec<Vec<NodeId>>) {
    let mut layers = Vec::new();
    let dag = keeping(s, all)
        .dag_layers(origin, |layer| {
            layers.push(layer.nodes().to_vec());
            Ok(false)
        })
        .unwrap();
    (dag, layers)
}

#[test]
fn pair_search_tie_breaks_to_the_newest_relationship() {
    // LABS-255 / ADR-0203: two parallel relationships 0→1 (r[0] older,
    // r[1] newer) plus 1→2 (r[2]). The Neo4j reference expands a node's
    // relationship chain newest-first, so its equal-hop tie-break picks
    // the trail through r[1]; both pair-search strategies must agree.
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(&[&[][..]; 3], &[(0, 1, "R"), (0, 1, "R"), (1, 2, "R")]);
    let view = ExecGraph::read(&g);
    // ADR-0037 shallow intersection (directed, max <= 3).
    let shallow = search(&view, Direction::Outgoing, 3);
    assert_eq!(pair(&shallow, n[0], n[2]).unwrap(), Some(vec![r[1], r[2]]));
    // ADR-0034 bidirectional BFS (max > 3, and the undirected pattern of
    // the openstreetmap walkthrough).
    let bidir = search(&view, Direction::Outgoing, 8);
    assert_eq!(pair(&bidir, n[0], n[2]).unwrap(), Some(vec![r[1], r[2]]));
    let undirected = search(&view, Direction::Both, 8);
    assert_eq!(
        pair(&undirected, n[0], n[2]).unwrap(),
        Some(vec![r[1], r[2]])
    );
}

#[test]
fn pair_search_returns_one_shortest_trail_on_both_strategies() {
    // 0→1→2→3 and the shortcut 0→4→3.
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(
        &[&[][..]; 5],
        &[
            (0, 1, "R"),
            (1, 2, "R"),
            (2, 3, "R"),
            (0, 4, "R"),
            (4, 3, "R"),
        ],
    );
    let view = ExecGraph::read(&g);
    for (dir, max) in [
        (Direction::Outgoing, 3),
        (Direction::Outgoing, 8),
        (Direction::Both, 3),
    ] {
        let s = search(&view, dir, max);
        assert_eq!(pair(&s, n[0], n[3]).unwrap(), Some(vec![r[3], r[4]]));
        assert_eq!(
            pair(&s.reversed(), n[3], n[0]).unwrap(),
            Some(vec![r[4], r[3]])
        );
        assert_eq!(pair(&s, n[1], n[3]).unwrap(), Some(vec![r[1], r[2]]));
    }
    let s = search(&view, Direction::Outgoing, 3);
    assert_eq!(pair(&s, n[3], n[0]).unwrap(), None);
    assert_eq!(
        pair(&search(&view, Direction::Both, 1), n[0], n[3]).unwrap(),
        None
    );
    assert_eq!(
        pair(&search(&view, Direction::Both, 0), n[0], n[4]).unwrap(),
        None
    );
}

#[test]
fn every_search_counts_its_expansions() {
    let Built {
        graph: g, nodes: n, ..
    } = build(&[&[][..]; 3], &[(0, 1, "R"), (1, 2, "R")]);
    let view = ExecGraph::read(&g);
    let s = search(&view, Direction::Outgoing, 8);
    let (_, expands) = counting_expands(|| pair(&s, n[0], n[2]).unwrap());
    assert!(expands > 0);
    let (_, expands) = counting_expands(|| s.dag(n[0], |_, _| Ok(false)).unwrap());
    assert_eq!(expands, 2);
}

#[test]
fn path_from_trail_walks_relationships_either_way() {
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(&[&[][..]; 3], &[(0, 1, "R"), (2, 1, "R")]);
    let view = ExecGraph::read(&g);
    let path = path_from_trail(&view, n[0], &[r[0], r[1]]);
    let ids = |p: &relate_core::Path| p.nodes.iter().map(|x| x.id).collect::<Vec<_>>();
    assert_eq!(ids(&path), n);
    assert_eq!(path.rels.iter().map(|x| x.id).collect::<Vec<_>>(), r);
}

#[test]
fn followable_needs_static_types_and_labels() {
    let shape = |cypher: &str| {
        let query = parse_and_lower(cypher).unwrap();
        let Some(Clause::Match { patterns, .. }) = query.parts[0].clauses.first() else {
            panic!("{cypher}: no MATCH");
        };
        let [PatternElement::Node(a), middle, PatternElement::Node(b)] =
            patterns[0].elements.as_slice()
        else {
            panic!("{cypher}: not a single relationship");
        };
        // Every var-length spelling lowers to the quantified element
        // (LABS-661); a plain one-hop rel keeps its Relationship element.
        let r = match middle {
            PatternElement::Relationship(r) => r,
            PatternElement::Quantified(qpp) => match qpp.elements.as_slice() {
                [PatternElement::Node(_), PatternElement::Relationship(r), PatternElement::Node(_)] => {
                    r
                }
                _ => panic!("{cypher}: not a single relationship"),
            },
            PatternElement::Node(_) => panic!("{cypher}: not a single relationship"),
        };
        followable(a, r, b)
    };
    for ok in [
        "MATCH (a)-[*]->(b) RETURN a",
        "MATCH (a:A:B)-[:R|S*]-(b:C) RETURN a",
        "MATCH (a:A&B)-[:R*1..3]->(b) RETURN a",
        // ADR-0776: a rel property map rides the per-relationship
        // admission, so it no longer disqualifies the searches.
        "MATCH (a)-[*1..3 {k: 1}]->(b) RETURN a",
    ] {
        assert!(shape(ok), "{ok}");
    }
    for rejected in [
        "MATCH (a:A|B)-[*]->(b) RETURN a",
        "MATCH (a)-[*]->(b:!B) RETURN a",
        "MATCH (a)-[:!R]->(b) RETURN a",
        "MATCH (a)-[:R&S]->(b) RETURN a",
    ] {
        assert!(!shape(rejected), "{rejected}");
    }
}

/// The start's whole reachable set is small and runs out first; the end's
/// ball must keep growing on its own, or its radius freezes and an
/// unbounded sweep never sees the bound `complete()` needs.
#[test]
fn an_exhausted_start_ball_leaves_the_end_ball_growing() {
    // 0→1→2→3 is the only way to the end 3. 0 also leads down a 40-node
    // dead-end spur, and three 100-node chains lead into 0, so the end's
    // frontier stays wider than the start's.
    let mut rels = vec![(0, 1, "R"), (1, 2, "R"), (2, 3, "R"), (0, 4, "R")];
    rels.extend((4..43).map(|i| (i, i + 1, "R")));
    for chain in 0..3 {
        let first = 44 + 100 * chain;
        rels.extend((first..first + 99).map(|i| (i, i + 1, "R")));
        rels.push((first + 99, 0, "R"));
    }
    let Built {
        graph: g, nodes: n, ..
    } = build(&[&[][..]; 344], &rels);
    let view = ExecGraph::read(&g);
    let s = search(&view, Direction::Outgoing, u32::MAX);
    let mut walk = ClassWalk::new(&s, n[0], n[3]);
    walk.each_trail(100, |_, _| Ok(false)).unwrap();
    let (end, start) = walk.radii();
    assert!(start < 100, "the spur runs out");
    assert_eq!(end + start, 100, "the end ball took the rest of the length");
}

/// The end's whole reachable set is small and runs out first: its bound is
/// exact from then on, so the start ball must not keep growing over the
/// start's large forward component.
#[test]
fn an_exhausted_end_ball_stops_the_start_ball() {
    // 0→1→2→3 reaches the end 3; 0 also leads down a 400-node spur.
    let mut rels = vec![(0, 1, "R"), (1, 2, "R"), (2, 3, "R"), (0, 4, "R")];
    rels.extend((4..403).map(|i| (i, i + 1, "R")));
    let Built {
        graph: g, nodes: n, ..
    } = build(&[&[][..]; 404], &rels);
    let view = ExecGraph::read(&g);
    let s = search(&view, Direction::Outgoing, u32::MAX);
    let mut walk = ClassWalk::new(&s, n[0], n[3]);
    walk.each_trail(300, |_, _| Ok(false)).unwrap();
    let (end, start) = walk.radii();
    assert!(end < 10, "the end ball runs out at its component");
    assert!(start < 10, "the start ball did not outgrow it: {start}");
}

#[test]
fn step_admission_reverses_step_orientation_across_directions() {
    let step = StepAdmission::new(Rc::new(|Step { from, to, .. }| Ok(from < to)), true, 7);
    assert!(step.row_invariant());
    assert_eq!(step.id(), 7);

    let fwd = [(0, 1, "R"), (1, 2, "R"), (0, 3, "R"), (3, 2, "R")];
    let inc = [(1, 0, "R"), (2, 1, "R"), (3, 0, "R"), (2, 3, "R")];
    let cases = [
        (Direction::Outgoing, &fwd[..]),
        (Direction::Incoming, &inc[..]),
        (Direction::Both, &fwd[..]),
    ];

    for (dir, edges) in cases {
        let Built {
            graph: g,
            nodes: n,
            rels: r,
        } = build(&[&[][..]; 4], edges);
        assert!(n[0] < n[1] && n[1] < n[2] && n[2] < n[3]);
        let view = ExecGraph::read(&g);

        for max in [3, 8] {
            let s = Search {
                step: Some(step.clone()),
                ..search(&view, dir, max)
            };
            assert!(!s.reversed);
            let rev = s.reversed();
            assert!(rev.reversed);
            assert_eq!(rev.dir, dir.flip());
            assert!(!rev.reversed().reversed);

            assert_eq!(
                rev.hops(n[2]).unwrap(),
                vec![PeerHop {
                    peer: n[1],
                    rid: r[1]
                }],
                "{dir:?}"
            );
            assert_eq!(
                pair(&s, n[0], n[2]).unwrap(),
                Some(vec![r[0], r[1]]),
                "{dir:?} max={max}"
            );
            assert_eq!(
                keeping(&s, true).all_shortest_trails(n[0], n[2]).unwrap(),
                vec![vec![r[0], r[1]]],
                "{dir:?} max={max}"
            );

            let mut cw_trails = Vec::new();
            let mut cw = ClassWalk::new(&s, n[0], n[2]);
            cw.each_trail(2, |trail, _| {
                cw_trails.push(trail.to_vec());
                Ok(false)
            })
            .unwrap();
            assert_eq!(cw_trails, vec![vec![r[0], r[1]]], "{dir:?} max={max}");

            let mut swept = Vec::new();
            let mut targets = vec![n[2]];
            targets.sort();
            s.sweep_levels(&[n[0]], 1, &targets, |depth, reached| {
                swept.push((depth, reached.to_vec()));
                Ok(0)
            })
            .unwrap();
            assert_eq!(swept, vec![(2, vec![(n[2], 1)])], "{dir:?} max={max}");
        }

        let s_pull = Search {
            step: Some(step.clone()),
            ..search(&view, dir, 2)
        };
        let mut swept_pull = Vec::new();
        s_pull
            .sweep_levels(&[n[0]], 1, &[n[2]], |depth, reached| {
                swept_pull.push((depth, reached.to_vec()));
                Ok(0)
            })
            .unwrap();
        assert_eq!(swept_pull, vec![(2, vec![(n[2], 1)])], "{dir:?} pull_final");

        let blocked_rel = RelAdmission::new(Rc::new(move |rid| Ok(rid != r[0])), true, 9);
        let s_both = Search {
            rels: Some(blocked_rel),
            step: Some(step.clone()),
            ..search(&view, dir, 8)
        };
        assert_eq!(pair(&s_both, n[0], n[2]).unwrap(), None, "{dir:?}");
    }
}

#[test]
fn layered_fan_records_inadmissible_endpoints_without_expanding_them() {
    let Built {
        graph: g,
        nodes: n,
        rels: r,
    } = build(
        &[&[][..]; 6],
        &[
            (0, 1, "R"),
            (1, 2, "R"),
            (0, 3, "R"),
            (3, 4, "R"),
            (1, 4, "R"),
            (3, 5, "R"),
        ],
    );
    let view = ExecGraph::read(&g);
    let blocked_a = n[1];
    let blocked_b = n[5];
    let s = Search {
        interior: Some(InteriorAdmission::new(
            Rc::new(move |id| Ok(id != blocked_a && id != blocked_b)),
            true,
            1,
        )),
        ..search(&view, Direction::Outgoing, 8)
    };

    for all in [false, true] {
        let mut layers = Vec::new();
        let mut trails_1 = Vec::new();
        let mut trails_4 = Vec::new();
        let dag = keeping(&s, all)
            .dag_layers(n[0], |layer| {
                let mut nodes = layer.nodes().to_vec();
                nodes.sort();
                if nodes.contains(&n[1]) {
                    trails_1 = layer.trails(&view, n[1])?;
                }
                if nodes.contains(&n[4]) {
                    trails_4 = layer.trails(&view, n[4])?;
                }
                layers.push(nodes);
                Ok(false)
            })
            .unwrap();

        assert_eq!(
            layers,
            vec![vec![n[0]], vec![n[1], n[3]], vec![n[4], n[5]]],
            "all={all}"
        );
        assert_eq!(trails_1, vec![vec![r[0]]], "all={all}");
        assert_eq!(trails_4, vec![vec![r[2], r[3]]], "all={all}");
        assert!(dag.trails(&view, n[2]).unwrap().is_empty(), "all={all}");
        assert_eq!(dag.trails(&view, n[5]).unwrap(), vec![vec![r[2], r[5]]]);
    }

    let Built {
        graph: g2,
        nodes: n2,
        rels: r2,
    } = build(&[&[][..]; 3], &[(0, 1, "R"), (1, 2, "R")]);
    let view2 = ExecGraph::read(&g2);
    let deny_all = Search {
        interior: Some(InteriorAdmission::new(Rc::new(|_| Ok(false)), true, 1)),
        ..search(&view2, Direction::Outgoing, 8)
    };
    let (dag2, layers2) = layers_of(&deny_all, n2[0], true);
    assert_eq!(layers2, vec![vec![n2[0]], vec![n2[1]]]);
    assert_eq!(dag2.trails(&view2, n2[1]).unwrap(), vec![vec![r2[0]]]);
    assert!(dag2.trails(&view2, n2[2]).unwrap().is_empty());

    assert_eq!(
        keeping(&deny_all, true)
            .all_shortest_trails(n2[0], n2[1])
            .unwrap(),
        vec![vec![r2[0]]]
    );
    assert!(keeping(&deny_all, true)
        .all_shortest_trails(n2[0], n2[2])
        .unwrap()
        .is_empty());
}

#[test]
fn multi_source_and_reach_gate_expansion_on_interior_admission() {
    let Built {
        graph: g, nodes: n, ..
    } = build(
        &[&[][..]; 5],
        &[
            (0, 1, "R"),
            (1, 2, "R"),
            (0, 3, "R"),
            (3, 4, "R"),
            (1, 4, "R"),
        ],
    );
    let view = ExecGraph::read(&g);
    let blocked = n[1];
    let mut targets = vec![n[1], n[2], n[4]];
    targets.sort();

    for max in [2, 4] {
        let s = Search {
            interior: Some(InteriorAdmission::new(
                Rc::new(move |id| Ok(id != blocked)),
                true,
                1,
            )),
            ..search(&view, Direction::Outgoing, max)
        };
        let mut levels = Vec::new();
        s.sweep_levels(&[n[0]], 1, &targets, |depth, reached| {
            let mut entries = reached.to_vec();
            entries.sort();
            levels.push((depth, entries));
            Ok(0)
        })
        .unwrap();
        assert_eq!(
            levels,
            vec![(1, vec![(n[1], 1)]), (2, vec![(n[4], 1)])],
            "max={max}"
        );
    }

    let s = Search {
        interior: Some(InteriorAdmission::new(
            Rc::new(move |id| Ok(id != blocked)),
            true,
            1,
        )),
        ..search(&view, Direction::Outgoing, 8)
    };
    let reached = s.reach(n[0], 100).unwrap().unwrap();
    assert!(reached.contains(&n[1]));
    assert!(reached.contains(&n[3]));
    assert!(reached.contains(&n[4]));
    assert!(!reached.contains(&n[2]));
}
