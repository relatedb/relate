//! `SinkStorage::SingleNode` group landing and finish helpers for
//! [`super::morsel_agg`].

use std::collections::hash_map::Entry as HashEntry;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::Projection;
use relate_model::ConstraintType;
use relate_names::NamedToken;

use crate::eval::bytecode::BATCH_ROWS;
use crate::group_key::GroupKey;
use crate::hash_seed::IdMap;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::bind_node_stub;
use crate::row::Row;

use super::agg_fold::Rank;
use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::{
    finish_accum_row, push_finished_group_rows, AggAccum, AggSpec, KeySpec,
};

/// Whether a `SingleNode(slot)` group key set is guaranteed unique across
/// distinct `NodeId`s on `slot`.
pub(super) enum KeyUniqueness {
    /// Distinct `NodeId`s can never collide (node variable in keys, or `NODE KEY`
    /// / `UNIQUE + EXISTS` constraint on a proven label).
    Always,
    /// Distinct `NodeId`s cannot collide as long as this `UNIQUE`-constrained
    /// property is non-null on every surviving anchor node.
    IfNonNull(NamedToken),
    /// Keys may collide across distinct `NodeId`s; post-merge is required.
    None,
}

/// Prove whether `key_specs` on a `SingleNode(slot)` anchor with required
/// `slot_labels` can never collide across distinct `NodeId`s.
pub(super) fn single_node_key_uniqueness(
    graph: &ExecGraph<'_>,
    slot: usize,
    slot_labels: &[NamedToken],
    key_specs: &[KeySpec],
) -> KeyUniqueness {
    if key_specs
        .iter()
        .any(|k| matches!(k, KeySpec::Node(s) if *s == slot))
    {
        return KeyUniqueness::Always;
    }
    if slot_labels.is_empty() || graph.has_write_overlay() {
        return KeyUniqueness::None;
    }
    let constraints = graph.named_constraints();
    let prop_token = |name: &str| -> Option<NamedToken> {
        key_specs.iter().find_map(|k| match k {
            KeySpec::NodeProp(s, tok) if *s == slot && tok.0.with_str(|t| t == name) => {
                Some(tok.clone())
            }
            _ => None,
        })
    };
    let mut single_unique: Option<(String, NamedToken)> = None;
    for c in &constraints {
        if c.relationship
            || c.properties.is_empty()
            || !slot_labels
                .iter()
                .any(|(l, _)| l.with_str(|s| s == c.label))
        {
            continue;
        }
        let Ok(ct) = c.kind.parse::<ConstraintType>() else {
            continue;
        };
        if !c.properties.iter().all(|p| prop_token(p).is_some()) {
            continue;
        }
        if ct == ConstraintType::Key {
            return KeyUniqueness::Always;
        }
        if ct == ConstraintType::Unique && c.properties.len() == 1 && single_unique.is_none() {
            if let Some(tok) = prop_token(&c.properties[0]) {
                single_unique = Some((c.label.clone(), tok));
            }
        }
    }
    let Some((label, tok)) = single_unique else {
        return KeyUniqueness::None;
    };
    let has_exists = constraints.iter().any(|c| {
        !c.relationship
            && c.label == label
            && c.properties.len() == 1
            && tok.0.with_str(|t| t == c.properties[0])
            && c.kind.parse::<ConstraintType>().ok() == Some(ConstraintType::Exists)
    });
    if has_exists {
        KeyUniqueness::Always
    } else {
        KeyUniqueness::IfNonNull(tok)
    }
}

/// Total boxed `DistinctAcc` heap bytes allocated per new group across all
/// aggregate specs.
pub(super) fn boxed_distinct_seat_bytes(agg_specs: &[AggSpec]) -> u64 {
    agg_specs.iter().map(AggSpec::boxed_distinct_bytes).sum()
}

pub(super) fn land_single_node<'g>(
    graph: &ExecGraph<'_>,
    agg_specs: &[AggSpec],
    groups: &'g mut IdMap<NodeId, Vec<AggAccum>>,
    node_order: &mut Vec<NodeId>,
    retained: &mut RetainedTotal,
    node: NodeId,
) -> Result<&'g mut [AggAccum]> {
    match groups.entry(node) {
        HashEntry::Occupied(entry) => Ok(entry.into_mut().as_mut_slice()),
        HashEntry::Vacant(entry) => {
            retained.add_single_node_landing(
                graph,
                SeatShape::of::<AggAccum>(agg_specs.len()),
                boxed_distinct_seat_bytes(agg_specs),
            )?;
            node_order.push(node);
            let accs: Vec<AggAccum> = agg_specs.iter().map(AggAccum::new).collect();
            Ok(entry.insert(accs).as_mut_slice())
        }
    }
}

fn for_each_single_node_group(
    graph: &ExecGraph<'_>,
    key_specs: &[KeySpec],
    node_order: &[NodeId],
    mut groups: IdMap<NodeId, Vec<AggAccum>>,
    mut yield_group: impl FnMut(Vec<Value>, Vec<AggAccum>) -> Result<()>,
) -> Result<()> {
    let mut prop_bufs: Vec<Vec<Option<Value>>> = key_specs
        .iter()
        .map(|k| {
            if matches!(k, KeySpec::NodeProp(_, _)) {
                vec![None; BATCH_ROWS]
            } else {
                Vec::new()
            }
        })
        .collect();

    for chunk_ids in node_order.chunks(BATCH_ROWS) {
        let chunk_len = chunk_ids.len();
        for (k_idx, key) in key_specs.iter().enumerate() {
            if let KeySpec::NodeProp(_, prop) = key {
                graph.node_prop_batch(chunk_ids, prop, &mut prop_bufs[k_idx][..chunk_len]);
            }
        }
        for (i, node_id) in chunk_ids.iter().enumerate() {
            let accs = groups
                .remove(node_id)
                .expect("node_order only records keys inserted into groups");
            let mut key_vals = Vec::with_capacity(key_specs.len());
            for (k_idx, key) in key_specs.iter().enumerate() {
                let val = match key {
                    KeySpec::Node(_) => bind_node_stub(graph, *node_id),
                    KeySpec::NodeProp(_, _) => prop_bufs[k_idx][i].take().unwrap_or(Value::Null),
                    KeySpec::Rel(_) => unreachable!("Rel key not allowed in SingleNode"),
                };
                key_vals.push(val);
            }
            yield_group(key_vals, accs)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_single_node(
    graph: &ExecGraph<'_>,
    output_items: &[Projection],
    ranks: &[Rank],
    key_specs: &[KeySpec],
    agg_specs_len: usize,
    needs_post_merge: bool,
    groups: IdMap<NodeId, Vec<AggAccum>>,
    node_order: Vec<NodeId>,
    retained: &mut RetainedTotal,
    group_charge: &mut WorkspaceCharge,
    rows: &mut Vec<Row>,
) -> Result<()> {
    if groups.is_empty() {
        return Ok(());
    }

    if !needs_post_merge {
        rows.reserve(node_order.len());
        for_each_single_node_group(graph, key_specs, &node_order, groups, |key_vals, accs| {
            rows.push(finish_accum_row(output_items, ranks, &key_vals, accs)?);
            Ok(())
        })?;
    } else {
        let mut merged: IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)> =
            IndexMap::with_capacity(node_order.len());
        let mut since_sync = 0usize;
        for_each_single_node_group(graph, key_specs, &node_order, groups, |key_vals, accs| {
            let group_keys: Vec<GroupKey> = key_vals.iter().map(GroupKey::new).collect();
            let map_slots = merged.len();
            match merged.entry(group_keys) {
                Entry::Occupied(mut entry) => {
                    let (_, existing_accs) = entry.get_mut();
                    for (a, b) in existing_accs.iter_mut().zip(accs) {
                        a.merge_from(b, retained, graph)?;
                    }
                }
                Entry::Vacant(entry) => {
                    retained.add_group_landing(
                        graph,
                        map_slots,
                        entry.key(),
                        key_vals.len(),
                        SeatShape::of::<AggAccum>(agg_specs_len),
                    )?;
                    entry.insert((key_vals, accs));
                }
            }
            since_sync += 1;
            if since_sync >= BATCH_ROWS {
                since_sync = 0;
                sync_group_charge(retained, group_charge)?;
            }
            Ok(())
        })?;
        sync_group_charge(retained, group_charge)?;
        push_finished_group_rows(output_items, ranks, merged.into_values(), rows)?;
    }
    Ok(())
}
