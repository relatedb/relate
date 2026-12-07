use super::*;
use crate::wire::plan_test_fixtures::{args_mut, plan_seek_wire_node, plan_wire_node};

/// LABS-1117: a chain rung without its hop count is the same
/// half-state the start trio rejects — the strict parse fails loudly
/// instead of accepting a rung the contract says carries its count.
#[test]
#[should_panic(
    expected = "plan wire KernelHops is a non-negative integer when KernelRung is chain"
)]
fn a_chain_rung_without_its_hop_count_fails_the_parse() {
    let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
    args_mut(&mut node).insert(
        plan_keys::KERNEL_RUNG.to_string(),
        CypherValue::Str("chain".into()),
    );
    let _ = plan_node_wire(&node);
}

#[test]
fn shortest_route_rung_decodes_as_payload_free() {
    let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
    args_mut(&mut node).insert(
        plan_keys::KERNEL_RUNG.to_string(),
        CypherValue::Str("shortest-route".into()),
    );
    let wire = plan_node_wire(&node);
    assert_eq!(
        wire.metrics.expect("a PROFILE node").kernel,
        Some(KernelRungWire::ShortestRoute)
    );
}

#[test]
#[should_panic(expected = "plan wire KernelHops rides only the chain rung")]
fn shortest_route_rung_rejects_kernel_hops() {
    let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
    args_mut(&mut node).insert(
        plan_keys::KERNEL_RUNG.to_string(),
        CypherValue::Str("shortest-route".into()),
    );
    args_mut(&mut node).insert(plan_keys::KERNEL_HOPS.to_string(), CypherValue::Int(2));
    let _ = plan_node_wire(&node);
}

/// ADR-0424: the vector-scan group decodes to the typed pair on a PROFILE
/// node, the group's two keys in the vocabulary's wire order.
#[test]
fn the_vector_scan_group_decodes_to_the_typed_pair() {
    let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
    for (key, count) in plan_keys::VECTOR_SCAN_GROUP_KEYS.into_iter().zip([0, 5]) {
        args_mut(&mut node).insert(key.to_string(), CypherValue::Int(count));
    }
    let wire = plan_node_wire(&node);
    let scans = wire.metrics.expect("a PROFILE node").vector_scan;
    assert_eq!((scans.value_scan, scans.companion), (0, 5));
}

/// A node with no vector scan decodes to the default pair, and the
/// group's two keys are distinct names (a copied key would alias them).
#[test]
fn a_node_without_the_vector_scan_group_decodes_to_zeros() {
    let node = plan_wire_node("Match", 0, Some(1), vec![]);
    let scans = plan_node_wire(&node)
        .metrics
        .expect("a PROFILE node")
        .vector_scan;
    assert_eq!((scans.value_scan, scans.companion), (0, 0));
    let [value, companion] = plan_keys::VECTOR_SCAN_GROUP_KEYS;
    assert_ne!(value, companion);
}

/// Half the group is the wire-contract break every other group keeps
/// loud: the producer emits the group together.
#[test]
#[should_panic(expected = "are an all-or-none group")]
fn half_a_vector_scan_group_fails_the_parse() {
    let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
    args_mut(&mut node).insert(
        plan_keys::VECTOR_SCAN_VALUE.to_string(),
        CypherValue::Int(1),
    );
    let _ = plan_node_wire(&node);
}

/// The one subtree-total pass (cumulative vs self): a node's own time
/// plus every descendant's — the leaf equals its own time, the root
/// sums the pipeline, an inner node's total lands under its id, and an
/// unprofiled subtree contributes zero.
#[test]
fn subtree_totals_map_the_tree() {
    // root(10) -> [scan(3), filter(2) -> [expand(5)]]: the root's
    // total is 10 + 3 + 2 + 5 = 20; the filter heads the expand.
    let expand = plan_wire_node("Expand", 3, Some(5), vec![]);
    let filter = plan_wire_node("Filter", 2, Some(2), vec![expand]);
    let scan = plan_wire_node("NodeByLabelScan", 1, Some(3), vec![]);
    let root = plan_wire_node("ProduceResults", 0, Some(10), vec![scan, filter]);
    let totals = plan_subtree_totals(&root);
    assert_eq!(totals[&0], 20, "the root's total covers the pipeline");
    assert_eq!(totals[&2], 7, "the filter's total heads the expand");
    assert_eq!(totals[&1], 3, "a leaf's total equals its own time");
    // An unprofiled node contributes nothing — an EXPLAIN tree's
    // totals are zero, never a fabricated number.
    let explain = plan_subtree_totals(&plan_wire_node("ProduceResults", 0, None, vec![]));
    assert_eq!(explain[&0], 0);
}

/// ADR-0486: the index-seek operators ride the wire like every other
/// operator — no operator-specific mapping anywhere in the form — the
/// typed accessor reading `NodeIndexSeekByRange` with its seek-line
/// details and its own count as the estimate.
#[test]
fn the_seek_operators_ride_the_wire_form() {
    let seek = plan_seek_wire_node(
        "NodeIndexSeekByRange",
        "RANGE INDEX n:User(age) WHERE age > 5, WHERE filter",
        5,
        1,
    );
    let point = plan_seek_wire_node(
        "NodeIndexSeek",
        "RANGE INDEX n:Person(name) WHERE name = 'Alice'",
        1,
        2,
    );
    let root = plan_wire_node("ProduceResults", 0, None, vec![seek, point]);
    let wire = plan_node_wire(&root);
    assert_eq!(wire.operator_type, "ProduceResults");
    let window = plan_node_wire(&wire.children[0]);
    assert_eq!(window.operator_type, "NodeIndexSeekByRange");
    assert_eq!(
        window.details,
        "RANGE INDEX n:User(age) WHERE age > 5, WHERE filter"
    );
    assert_eq!(window.estimated_rows, Some(5));
    let read = plan_node_wire(&wire.children[1]);
    assert_eq!(read.operator_type, "NodeIndexSeek");
    assert_eq!(
        read.details,
        "RANGE INDEX n:Person(name) WHERE name = 'Alice'"
    );
    assert_eq!(read.estimated_rows, Some(1));
}
