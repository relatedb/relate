//! The column origin of the one 0-hop grouped aggregate fold (ADR-0734
//! point 3, "Aggregate"): the fold ([`super::morsel_agg_zero_hop_grouped`])
//! reads each property slot from the attached column source's typed column
//! when the source serves the batch, and a whole row group the predicate's
//! zone answers is folded from its statistics without decoding a column.
//!
//! No accumulator, group table or finish lives here: the fold owns those, and
//! the accumulators are the shared [`super::morsel_agg_types`] ones. This
//! module is only the decoded/zone-folded column origin.

use relate_core::{NodeId, Result, Value};
use relate_ir::{AggregateKind, BinaryOp, Expr, NodePattern};
use relate_names::NamedToken;

use crate::eval::bytecode::zone::{compare_bounds, Bounds};
use crate::eval::bytecode::BATCH_ROWS;
use crate::exec::chunk::{Column, ColumnZone};
use crate::exec::kernels::program::Prog;
use crate::exec::morsel_agg_types::AggAccum;
use crate::overlay::{ExecGraph, RetainedTotal};

use super::morsel_agg_zero_hop_grouped::{ZeroHopAgg, ZeroHopOperand};

// The test-side high-water mark of the fold's charged group state: the
// streaming differential reads it to show the retained total is the group
// table, independent of how many row groups the source decodes.
#[cfg(test)]
thread_local! {
    static PEAK_RETAINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take (and clear) the fold's peak charged group bytes.
#[cfg(test)]
pub(crate) fn take_peak_retained() -> u64 {
    PEAK_RETAINED.with(|peak| peak.replace(0))
}

#[cfg(test)]
pub(super) fn note_peak_retained(bytes: u64) {
    PEAK_RETAINED.with(|peak| peak.set(peak.get().max(bytes)));
}

/// One property slot's batch for the fold: the typed decoded column when the
/// column source serves the whole batch, else the scattered
/// `node_prop_batch` values.
pub(super) struct PropBatch {
    values: Vec<Option<Value>>,
    column: Option<Column>,
}

impl PropBatch {
    pub(super) fn new() -> Self {
        Self {
            values: vec![None; BATCH_ROWS],
            column: None,
        }
    }

    /// Read `prop` for `ids`: the column origin's typed column when the tier
    /// covers the whole batch, else the ordinary batched read (the compact
    /// records answer a residual key).
    pub(super) fn load(
        &mut self,
        graph: &ExecGraph<'_>,
        ids: &[NodeId],
        prop: &NamedToken,
    ) -> Result<()> {
        self.column = graph.node_scan_column(prop, ids)?;
        if self.column.is_none() {
            graph.node_prop_batch(ids, prop, &mut self.values[..ids.len()])?;
        }
        Ok(())
    }

    pub(super) fn value(&mut self, row: usize) -> Value {
        match &mut self.column {
            Some(column) => column.value_at(row),
            None => self.values[row].take().unwrap_or(Value::Null),
        }
    }
}

/// A predicate a whole row group's zone answers: its property key, the
/// comparison and the bound.
pub(super) struct ZoneAnswer {
    pub(super) op: BinaryOp,
    pub(super) bound: Expr,
    pub(super) key: NamedToken,
}

/// The zone answer for the fold's shape, if one applies: no grouping key, a
/// label-less unfiltered node whose one conjunct is a comparison on a
/// property, and only aggregates the zone can compute — counts, and min/max
/// over the predicate's own key. A sum, an average or any other key declines.
pub(super) fn zone_answer(
    prog: &Prog,
    node: &NodePattern,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
) -> Option<ZoneAnswer> {
    if !keys.is_empty() {
        return None;
    }
    if !node.labels.is_empty()
        || node.label_expr.is_some()
        || node.properties.is_some()
        || node.where_clause.is_some()
    {
        return None;
    }
    let Prog::Cmp { key, op, bound } = prog else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Lte | BinaryOp::Gte
    ) {
        return None;
    }
    for agg in aggs {
        let on_key = matches!(&agg.operand, ZeroHopOperand::Prop(prop) if prop.0 == key.0);
        let computable = match agg.kind {
            AggregateKind::Count => {
                on_key || matches!(agg.operand, ZeroHopOperand::Star | ZeroHopOperand::Node)
            }
            AggregateKind::Min | AggregateKind::Max => on_key,
            _ => false,
        };
        if !computable {
            return None;
        }
    }
    Some(ZoneAnswer {
        op: *op,
        bound: bound.clone(),
        key: key.clone(),
    })
}

/// Whether `zone` proves every row of the group satisfies `op bound` — the
/// dual of the batch filter's skip decision, from the same zone-bound
/// comparison ([`compare_bounds`]): its truth set is `{true}` for every pair
/// of the zone's bounds, which an inexact pair collapsed to one bound never
/// yields. A group holding a null cannot be proved: a null row is null, never
/// true, so a count over the group would overcount it.
pub(crate) fn zone_entails(op: BinaryOp, bound: &Value, zone: &ColumnZone) -> bool {
    if zone.null_present() {
        return false;
    }
    let Some((min, max)) = zone.min_max() else {
        return false;
    };
    let bounds = Bounds {
        lo: min,
        hi: max,
        exact: zone.bounds_exact(),
    };
    let (may_true, may_false, may_null) = compare_bounds(bounds, Bounds::single(bound), op);
    may_true && !may_false && !may_null
}

/// Whether the zone's bounds are the group's values, so a min or max may
/// fold them: a string zone's bounds are the writer's `bounded_min`/
/// `bounded_max` truncation (64 bytes, a lower and an upper bound), not the
/// values, so a min or max over a string key declines and the group is
/// decoded. A count reads only the predicate, never the bound, so it still
/// folds.
pub(super) fn zone_bounds_are_values(aggs: &[ZeroHopAgg<'_>], zone: &ColumnZone) -> bool {
    let folds_extreme = aggs
        .iter()
        .any(|agg| matches!(agg.kind, AggregateKind::Min | AggregateKind::Max));
    !folds_extreme
        || !matches!(
            zone.min_max(),
            Some((Value::String(_), _)) | Some((_, Value::String(_)))
        )
}

/// Fold one zone-entailed group into the ungrouped accumulators without
/// decoding a column.
pub(super) fn fold_zone(
    accs: &mut [AggAccum],
    aggs: &[ZeroHopAgg<'_>],
    rows: usize,
    zone: &ColumnZone,
    graph: &ExecGraph<'_>,
    retained: &mut RetainedTotal,
) -> Result<()> {
    let rows = i64::try_from(rows).map_err(|_| relate_core::Error::semantic("count overflow"))?;
    for (idx, agg) in aggs.iter().enumerate() {
        match agg.kind {
            AggregateKind::Count => accs[idx].add_count(rows)?,
            AggregateKind::Min | AggregateKind::Max => {
                let (min, max) = zone.min_max().expect("an entailed group has bounds");
                let value = if matches!(agg.kind, AggregateKind::Min) {
                    min
                } else {
                    max
                };
                accs[idx].offer_val(graph, value, retained)?;
            }
            _ => unreachable!("the zone answer admits only zone-computable aggregates"),
        }
    }
    #[cfg(test)]
    note_peak_retained(retained.total());
    Ok(())
}
