//! The constrained-value scope's predicates: which labels, relationship types
//! and property ids a constraint makes the maintenance seams read. Every
//! answer is compared with the set a spec was built from, over ids that
//! overlap between the node and the relationship side so a predicate that
//! reads the wrong side's set is told apart.

use relate_names::{LabelId, PropKeyId, RelTypeId};

use super::super::{ConstraintKeyScope, KeySpec, SpecSide};

fn prop(raw: u32) -> PropKeyId {
    PropKeyId::from_raw(raw)
}

/// A node constraint on label 1 over property 10, and a relationship
/// constraint on type 1 over property 20: the node label and the
/// relationship type share the raw id 1 on purpose.
fn scope() -> ConstraintKeyScope {
    let node = KeySpec {
        name: "n".into(),
        side: SpecSide::Node {
            label_id: LabelId::from_raw(1),
        },
        property_ids: [prop(10)].into(),
    };
    let rel = KeySpec {
        name: "r".into(),
        side: SpecSide::Rel {
            type_id: RelTypeId::from_raw(1),
        },
        property_ids: [prop(20)].into(),
    };
    ConstraintKeyScope::from_specs([&node, &rel])
}

fn labels(raw: &[u32]) -> Vec<LabelId> {
    raw.iter().copied().map(LabelId::from_raw).collect()
}

#[test]
fn a_node_label_is_constrained_only_when_a_node_constraint_names_it() {
    let scope = scope();
    for (probe, expected) in [
        (&[1][..], true),
        (&[2][..], false),
        (&[][..], false),
        (&[2, 1][..], true),
        (&[2, 3][..], false),
    ] {
        assert_eq!(
            scope.touches_node_labels(&labels(probe)),
            expected,
            "{probe:?}"
        );
    }
}

#[test]
fn a_property_key_is_constrained_on_the_side_that_names_it() {
    let scope = scope();
    for (raw, node, rel) in [(10, true, false), (20, false, true), (30, false, false)] {
        assert_eq!(scope.touches_node_key(prop(raw)), node, "node key {raw}");
        assert_eq!(scope.touches_rel_key(prop(raw)), rel, "rel key {raw}");
    }
}

#[test]
fn a_node_is_in_scope_by_its_label_or_by_any_of_its_keys() {
    let scope = scope();
    let touches = |label_ids: &[u32], keys: &[u32]| {
        scope.touches_node(&labels(label_ids), keys.iter().copied().map(prop))
    };
    assert!(touches(&[1], &[]), "a constrained label alone qualifies");
    assert!(touches(&[], &[10]), "a constrained key alone qualifies");
    assert!(touches(&[1], &[10]), "both qualify");
    assert!(touches(&[2], &[30, 10]), "one constrained key among others");
    assert!(!touches(&[2], &[30]), "neither is constrained");
    assert!(!touches(&[], &[]), "an empty node is outside the scope");
    assert!(
        !touches(&[2], &[20]),
        "a relationship's key is not a node's"
    );
}

#[test]
fn a_relationship_is_in_scope_by_its_type_or_by_any_of_its_keys() {
    let scope = scope();
    let touches = |type_id: u32, keys: &[u32]| {
        scope.touches_rel(RelTypeId::from_raw(type_id), keys.iter().copied().map(prop))
    };
    assert!(touches(1, &[]), "a constrained type alone qualifies");
    assert!(touches(2, &[20]), "a constrained key alone qualifies");
    assert!(touches(1, &[20]), "both qualify");
    assert!(touches(2, &[30, 20]), "one constrained key among others");
    assert!(!touches(2, &[30]), "neither is constrained");
    assert!(!touches(2, &[]), "an unconstrained type with no keys");
    assert!(!touches(2, &[10]), "a node's key is not a relationship's");
}

#[test]
fn the_estimate_reads_the_refund_a_committed_holder_would_release() {
    use super::{seeded_constrained, tuple};
    use crate::graph::EntityId;
    use crate::redo::RedoOp;
    use relate_core::Value;

    let graph = seeded_constrained();
    let held = tuple([Value::Int(1)]);
    let refund_of = |name: &str, tuple: &_, entity: EntityId| {
        graph.with_constraint_keys(|index| index.refund_for(name, tuple, entity))
    };
    let before = graph.constraint_keys_structure_bytes();
    let refund = refund_of("c", &held, EntityId::Node(0));
    assert!(
        refund > 1,
        "a held tuple refunds its charged bytes: {refund}"
    );
    // The reference: the bytes the same holder's removal actually frees.
    graph
        .apply_redo(vec![RedoOp::DeleteNode { id: 0 }], 3)
        .unwrap();
    assert_eq!(
        before - graph.constraint_keys_structure_bytes(),
        refund,
        "the estimate reads the arithmetic `free_entry` applies"
    );
    // The two legitimate misses refund nothing.
    assert_eq!(refund_of("absent", &held, EntityId::Node(0)), 0);
    assert_eq!(
        refund_of("c", &tuple([Value::Int(99)]), EntityId::Node(0)),
        0
    );
}
