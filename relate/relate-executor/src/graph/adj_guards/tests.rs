use std::collections::BTreeMap;

use relate_core::NodeId;

use super::LabelSetBitmap;
use crate::graph::Graph;

fn node(g: &Graph, labels: &[&str]) -> NodeId {
    g.create_node(
        labels.iter().map(|l| (*l).to_string()).collect(),
        BTreeMap::new(),
    )
    .unwrap()
}

fn admits(g: &Graph, id: NodeId, bitmap: &LabelSetBitmap) -> bool {
    let ts = g.commit_ts();
    g.morsel_read_guards()
        .nodes
        .admits_bitmap_at(id, ts, bitmap)
}

#[test]
fn compile_admits_required_and_any_of() {
    let g = Graph::default();
    let ab = node(&g, &["A", "B"]);
    let a = node(&g, &["A"]);
    let c = node(&g, &["C"]);
    let (la, lb, lc) = (
        g.label_id("A").unwrap(),
        g.label_id("B").unwrap(),
        g.label_id("C").unwrap(),
    );

    let required = LabelSetBitmap::compile(g.interner(), &[la, lb], &[], false);
    assert!(admits(&g, ab, &required));
    assert!(!admits(&g, a, &required), "A alone lacks B");
    assert!(!admits(&g, c, &required));

    let any_of = LabelSetBitmap::compile(g.interner(), &[], &[lb, lc], false);
    assert!(admits(&g, ab, &any_of));
    assert!(admits(&g, c, &any_of));
    assert!(!admits(&g, a, &any_of), "A alone has neither B nor C");
}

#[test]
fn an_impossible_requirement_admits_nothing() {
    let g = Graph::default();
    let a = node(&g, &["A"]);
    let bitmap = LabelSetBitmap::compile(g.interner(), &[], &[], true);
    assert!(!admits(&g, a, &bitmap));
}

#[test]
fn intersect_admits_only_nodes_both_sides_admit() {
    let g = Graph::default();
    let ab = node(&g, &["A", "B"]);
    let a = node(&g, &["A"]);
    let b = node(&g, &["B"]);
    let (la, lb) = (g.label_id("A").unwrap(), g.label_id("B").unwrap());

    let has_a = LabelSetBitmap::compile(g.interner(), &[la], &[], false);
    let has_b = LabelSetBitmap::compile(g.interner(), &[lb], &[], false);
    let both = has_a.intersect(&has_b, g.interner());
    assert!(admits(&g, ab, &both));
    assert!(!admits(&g, a, &both));
    assert!(!admits(&g, b, &both));

    let impossible = LabelSetBitmap::compile(g.interner(), &[], &[], true);
    let none = has_a.intersect(&impossible, g.interner());
    assert!(!admits(&g, ab, &none), "an impossible side admits nothing");
}

#[test]
fn label_sets_past_the_inline_word_are_covered_by_the_overflow_words() {
    let g = Graph::default();
    // 70 single-label sets put label set ids past the 64-bit inline word.
    let nodes: Vec<NodeId> = (0..70).map(|i| node(&g, &[&format!("L{i}")])).collect();
    let late = g.label_id("L67").unwrap();
    let early = g.label_id("L3").unwrap();

    let bitmap = LabelSetBitmap::compile(g.interner(), &[late], &[], false);
    assert!(
        admits(&g, nodes[67], &bitmap),
        "a set in the overflow words"
    );
    assert!(!admits(&g, nodes[3], &bitmap));
    assert!(!admits(&g, nodes[66], &bitmap));

    let bitmap = LabelSetBitmap::compile(g.interner(), &[early], &[], false);
    assert!(admits(&g, nodes[3], &bitmap), "a set in the inline word");
    assert!(!admits(&g, nodes[67], &bitmap));
}

#[test]
fn a_set_interned_after_compilation_falls_back_to_the_exact_label_check() {
    let g = Graph::default();
    node(&g, &["A"]);
    let la = g.label_id("A").unwrap();
    let bitmap = LabelSetBitmap::compile(g.interner(), &[la], &[], false);

    // Interned after `bitmap` was compiled: past its `covered` range.
    let late_hit = node(&g, &["A", "Late"]);
    let late_miss = node(&g, &["Other"]);
    assert!(admits(&g, late_hit, &bitmap), "fallback finds the label");
    assert!(!admits(&g, late_miss, &bitmap));
}
