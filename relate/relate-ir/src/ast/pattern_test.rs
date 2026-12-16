//! The pattern-model pins: the retained-list family
//! (`types_are_complete_filter`, `type_expr_is_single_static_type`,
//! `has_static_labels`) over the `rel`/node fixtures, and the node's
//! label predicates — the seek/exact split and the one `label_scan`
//! classification with the exactness predicate beside it (the merged
//! exact-set pin). The `LabelExpr` leaf fixtures come from the shared
//! `label_expr_fixtures` kit, the one spelling this suite and
//! `label_expr`'s own suite build their subjects from.

use super::super::label_expr_fixtures::{dynamic, label};
use super::{
    LabelExpr, LabelScanShape, PathCount, PathPattern, PathSelector, RelPattern, SmallName,
};

fn node(labels: &[&str], label_expr: Option<LabelExpr>) -> super::NodePattern {
    let mut np = super::NodePattern::anonymous();
    np.labels = labels
        .iter()
        .map(|name| relate_names::unresolved(SmallName::from_name(name)))
        .collect();
    np.label_expr = label_expr;
    np
}

fn rel(types: &[&str], type_expr: Option<LabelExpr>) -> RelPattern {
    RelPattern {
        types: types
            .iter()
            .map(|name| relate_names::unresolved(SmallName::from_name(name)))
            .collect(),
        type_expr,
        ..RelPattern::anonymous()
    }
}

/// The `types` list is the complete filter for an absent expression
/// (the untyped hop included) and for an expression spelling exactly
/// the non-empty list; an empty `Or` (matches nothing), a negation, or
/// a list the expression does not spell is not.
#[test]
fn types_are_the_complete_filter_only_when_the_list_says_all_of_it() {
    assert!(rel(&[], None).types_are_complete_filter());
    assert!(rel(&["A"], None).types_are_complete_filter());
    assert!(rel(&["A"], Some(label("A"))).types_are_complete_filter());
    assert!(rel(
        &["A", "B"],
        Some(LabelExpr::Or(vec![label("A"), label("B")]))
    )
    .types_are_complete_filter());
    assert!(!rel(&[], Some(LabelExpr::Or(Vec::new()))).types_are_complete_filter());
    assert!(!rel(&["A"], Some(LabelExpr::Not(Box::new(label("A"))))).types_are_complete_filter());
    assert!(!rel(&["A"], Some(label("B"))).types_are_complete_filter());
    assert!(!rel(&[], Some(LabelExpr::Wildcard)).types_are_complete_filter());
}

/// `has_static_labels` is the derivation's criterion on the node:
/// no expression answers true, the derivation's shapes answer true
/// (the vocabulary table for the shapes lives in
/// `label_expr`'s tests), everything else false.
#[test]
fn has_static_labels_is_the_nodes_derivation_criterion() {
    let mut np = super::NodePattern::anonymous();
    assert!(np.has_static_labels(), "no expression: no requirement");
    np.label_expr = Some(label("A"));
    assert!(np.has_static_labels());
    np.label_expr = Some(LabelExpr::And(vec![
        LabelExpr::And(vec![label("A"), label("B")]),
        label("C"),
    ]));
    assert!(np.has_static_labels(), "a grouped conjunction is static");
    np.label_expr = Some(LabelExpr::Or(vec![label("A"), label("B")]));
    assert!(!np.has_static_labels());
}

/// The predicate split: the retained list keys a seek population
/// whenever it is non-empty; it serves the requirement by name only
/// when it is the whole requirement — no expression, or a static
/// conjunction it spells. The mixed rows are the split: a base the
/// exact predicate declines and the seek predicate takes, with
/// exactness (`has_static_labels`) false beside it.
#[test]
fn the_seek_predicate_and_the_exact_predicate_split_on_the_mixed_rows() {
    let rows: Vec<(super::NodePattern, bool, bool, bool)> = vec![
        (node(&[], None), false, true, true),
        (node(&["A"], None), true, true, true),
        (
            node(
                &["A", "B"],
                Some(LabelExpr::And(vec![label("A"), label("B")])),
            ),
            true,
            true,
            true,
        ),
        // A stale empty pairing a producer left behind: neither
        // predicate takes it (the expression's own shape stays
        // exact).
        (
            node(&[], Some(LabelExpr::And(vec![label("A"), label("B")]))),
            false,
            false,
            true,
        ),
        // The issue's shape and the disjunct-beside-leaf spelling: a
        // positive base keys a seek, never a by-name serve, and
        // never exactness.
        (
            node(
                &["Cell"],
                Some(LabelExpr::And(vec![
                    label("Cell"),
                    LabelExpr::Not(Box::new(label("Symbol"))),
                ])),
            ),
            true,
            false,
            false,
        ),
        (
            node(
                &["C"],
                Some(LabelExpr::And(vec![
                    LabelExpr::Or(vec![label("A"), label("B")]),
                    label("C"),
                ])),
            ),
            true,
            false,
            false,
        ),
        // Bare negation and disjunction: no base, no seek.
        (
            node(&[], Some(LabelExpr::Not(Box::new(label("Symbol"))))),
            false,
            false,
            false,
        ),
        (
            node(&[], Some(LabelExpr::Or(vec![label("A"), label("B")]))),
            false,
            false,
            false,
        ),
    ];
    for (np, keys_seek, serves_by_name, exact) in rows {
        assert_eq!(
            np.labels_key_a_seek_population(),
            keys_seek,
            "{np:?}: the superset seek predicate"
        );
        assert_eq!(
            np.labels_serve_by_name(),
            serves_by_name,
            "{np:?}: the exact by-name predicate"
        );
        assert_eq!(
            np.has_static_labels(),
            exact,
            "{np:?}: exactness stays its own predicate"
        );
    }
}

/// The one `label_scan` classification, the exactness predicate
/// beside it — the merged exact-set pin: the exact conjunction shapes
/// take the Exact arm, a fold shape keeps the Disjunction arm whether
/// its base is populated or not (the per-arm intersection answering
/// exactly where a base-keyed superset scan would not), the residual
/// mixed shape's non-empty base claims the Superset arm as a scan the
/// per-candidate check narrows, and every shape with no population
/// and no fold takes the all-nodes tail. `scan_answers_exactly` is
/// the exact set — every Exact row and every Disjunction row, never a
/// Superset or All row — so a capped caller (the kernels' gate, the
/// funnel's capped count) must not size a side by those scans'
/// lengths.
#[test]
fn label_scan_classifies_each_shape_once() {
    let shape = |np: &super::NodePattern| match np.label_scan() {
        LabelScanShape::Exact => "exact",
        LabelScanShape::Superset => "superset",
        LabelScanShape::Disjunction(_) => "disjunction",
        LabelScanShape::All => "all",
    };
    let rows: Vec<(super::NodePattern, &str, bool)> = vec![
        // The untyped node keeps the exact arm over an empty list —
        // the both-empty decline inside the lookup.
        (node(&[], None), "exact", true),
        (node(&["A"], None), "exact", true),
        (
            node(
                &["A", "B"],
                Some(LabelExpr::And(vec![label("A"), label("B")])),
            ),
            "exact",
            true,
        ),
        // A stale empty pairing a producer left behind: no population
        // keys a scan, and the list never serves the requirement by
        // name.
        (
            node(&[], Some(LabelExpr::And(vec![label("A"), label("B")]))),
            "all",
            false,
        ),
        // The residual mixed shape: a non-foldable expression's
        // non-empty base claims the superset arm — a scan whose
        // length says nothing about the match count.
        (
            node(
                &["Cell"],
                Some(LabelExpr::And(vec![
                    label("Cell"),
                    LabelExpr::Not(Box::new(label("Symbol"))),
                ])),
            ),
            "superset",
            false,
        ),
        // The fold shapes (LABS-1083, both spellings, base populated
        // or not): the Disjunction arm answers per arm, exactly.
        (
            node(
                &["C"],
                Some(LabelExpr::And(vec![
                    LabelExpr::Or(vec![label("A"), label("B")]),
                    label("C"),
                ])),
            ),
            "disjunction",
            true,
        ),
        (
            node(
                &["C"],
                Some(LabelExpr::And(vec![
                    label("C"),
                    LabelExpr::Or(vec![label("A"), label("B")]),
                ])),
            ),
            "disjunction",
            true,
        ),
        (
            node(
                &[],
                Some(LabelExpr::And(vec![
                    label("C"),
                    LabelExpr::Or(vec![label("A"), label("B")]),
                ])),
            ),
            "disjunction",
            true,
        ),
        (
            node(&[], Some(LabelExpr::Or(vec![label("A"), label("B")]))),
            "disjunction",
            true,
        ),
        // No population, no fold: the all-nodes tail.
        (
            node(&[], Some(LabelExpr::Not(Box::new(label("Symbol"))))),
            "all",
            false,
        ),
        (node(&[], Some(LabelExpr::Wildcard)), "all", false),
        (node(&[], Some(dynamic())), "all", false),
    ];
    for (np, want, exact) in rows {
        assert_eq!(shape(&np), want, "{np:?}");
        assert_eq!(
            np.scan_answers_exactly(),
            exact,
            "{np:?}: the exact set, never the scan classification"
        );
    }
}

/// The single-type predicate's spec: the retained `types` list
/// serves an absent expression (untyped — every type) and a single
/// label the one-entry list spells, cross-checked against the list
/// (`type_expr_is_static_types`); every other expression — a
/// disjunction the kernel's disjunction-list reads do serve, but
/// not this predicate; a conjunction, which no list spells; a
/// negation; a wildcard; a label the list does not mirror — keeps
/// the walker's own evaluation.
#[test]
fn the_types_list_serves_a_single_static_type_only() {
    assert!(rel(&[], None).type_expr_is_single_static_type());
    assert!(rel(&["A"], Some(label("A"))).type_expr_is_single_static_type());
    assert!(!rel(&[], Some(label("A"))).type_expr_is_single_static_type());
    assert!(!rel(&["A", "B"], Some(label("A"))).type_expr_is_single_static_type());
    assert!(!rel(&["A"], Some(label("B"))).type_expr_is_single_static_type());
    assert!(!rel(
        &["A", "B"],
        Some(LabelExpr::Or(vec![label("A"), label("B")]))
    )
    .type_expr_is_single_static_type());
    assert!(
        !rel(&["A"], Some(LabelExpr::And(vec![label("A"), label("B")])))
            .type_expr_is_single_static_type()
    );
    assert!(
        !rel(&["A"], Some(LabelExpr::Not(Box::new(label("A"))))).type_expr_is_single_static_type()
    );
    assert!(!rel(&["A"], Some(LabelExpr::Wildcard)).type_expr_is_single_static_type());
}

#[test]
fn path_selector_selectivity_pins_every_variant() {
    let pattern_with = |selector: Option<PathSelector>| PathPattern {
        selector,
        ..PathPattern::default()
    };

    assert!(!pattern_with(None).has_selective_selector());

    let variants = [
        PathSelector::All,
        PathSelector::Any(None),
        PathSelector::Any(Some(PathCount::Literal(2))),
        PathSelector::AnyShortest,
        PathSelector::AllShortest,
        PathSelector::Shortest {
            count: Some(PathCount::Literal(2)),
            group: false,
        },
        PathSelector::Shortest {
            count: Some(PathCount::Literal(2)),
            group: true,
        },
    ];
    for selector in variants {
        let expected = match &selector {
            PathSelector::All => false,
            PathSelector::Any(_)
            | PathSelector::AnyShortest
            | PathSelector::AllShortest
            | PathSelector::Shortest { .. } => true,
        };
        assert_eq!(
            pattern_with(Some(selector.clone())).has_selective_selector(),
            expected,
            "{selector:?}"
        );
    }
}
