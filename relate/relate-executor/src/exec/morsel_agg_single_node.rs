//! `SinkStorage::SingleNode` group landing and finish helpers for
//! [`super::morsel_agg`].

use std::collections::hash_map::Entry as HashEntry;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::Projection;

use crate::eval::bytecode::BATCH_ROWS;
use crate::group_key::GroupKey;
use crate::hash_seed::IdMap;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::bind_node_stub;
use crate::row::Row;

use super::agg_fold::{project_ranked_row, Rank};
use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::{AggAccum, AggSpec, KeySpec};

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
                graph.node_prop_batch(chunk_ids, prop, &mut prop_bufs[k_idx][..chunk_len])?;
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
            let finished: Result<Vec<Value>> = accs.into_iter().map(|a| a.finish()).collect();
            let vals = finished?;
            rows.push(project_ranked_row(output_items, ranks, &key_vals, |a| {
                vals[a].clone()
            }));
            Ok(())
        })?;
    } else {
        let mut merged: IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)> =
            IndexMap::with_capacity(node_order.len());
        for_each_single_node_group(graph, key_specs, &node_order, groups, |key_vals, accs| {
            let group_keys: Vec<GroupKey> = key_vals.iter().map(GroupKey::new).collect();
            if !merged.contains_key(&group_keys) {
                let map_slots = merged.len();
                retained.add_group_landing(
                    graph,
                    map_slots,
                    &group_keys,
                    key_vals.len(),
                    SeatShape::of::<AggAccum>(agg_specs_len),
                )?;
            }
            match merged.entry(group_keys) {
                Entry::Occupied(mut entry) => {
                    let (_, existing_accs) = entry.get_mut();
                    for (a, b) in existing_accs.iter_mut().zip(accs) {
                        a.merge_from(b, retained, graph)?;
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert((key_vals, accs));
                }
            }
            sync_group_charge(retained, group_charge)?;
            Ok(())
        })?;
        rows.reserve(merged.len());
        for (key_vals, accs) in merged.into_values() {
            let finished: Result<Vec<Value>> = accs.into_iter().map(|a| a.finish()).collect();
            let vals = finished?;
            rows.push(project_ranked_row(output_items, ranks, &key_vals, |a| {
                vals[a].clone()
            }));
        }
    }
    Ok(())
}
