//! Composable morsel aggregate sink (ADR-0730).
//!
//! Subsumes and retires bespoke `agg_fold/one_hop.rs` and `agg_fold/path.rs`
//! by composing an aggregate sink directly with `morsel_pipeline` and batched
//! property extraction via `ctx.graph.node_prop_batch` (`PropStore::point_batch`).

use std::collections::BTreeMap;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::{classify_aggregate, AggregateKind, Expr, PathPattern};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::eval;
use crate::group_key::GroupKey;
use crate::hash_seed::IdMap;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, rel_variable_row_bound};
use crate::row::Row;

use super::agg_fold::{
    finish_folded_rows, fold_agg_projection, note_path_bindings, FoldedReturn, Rank,
};
use super::degree_count::{AggGroupMode, DegreeAggTarget, MorselAggDegreePlan};
use super::kernels::matcher::{self, Chain};
use super::kernels::scan_segment;
use super::match_folds::FoldCtx;
use super::morsel_agg_single_node::{
    boxed_distinct_seat_bytes, finish_single_node, land_single_node,
};
use super::morsel_agg_types::{
    classify_agg, classify_key, finish_accum_row, push_finished_group_rows, AggAccum, AggSpec,
    KeySpec,
};
use super::morsel_pipeline::{MorselChunk, MorselSink, PipelineRunner};
use super::pushdown::{flatten_and_owned, match_scope, Residual};

pub(super) enum SinkStorage {
    Ungrouped {
        accs: Vec<AggAccum>,
    },
    SingleNode {
        slot: usize,
        needs_post_merge: bool,
        groups: IdMap<NodeId, Vec<AggAccum>>,
        node_order: Vec<NodeId>,
    },
    General {
        groups: IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>,
    },
}

fn single_node_key_slot(key_specs: &[KeySpec], agg_specs: &[AggSpec]) -> Option<(usize, bool)> {
    if key_specs.is_empty() {
        return None;
    }
    let first_slot = match key_specs[0] {
        KeySpec::Node(s) | KeySpec::NodeProp(s, _) => s,
        KeySpec::Rel(_) => return None,
    };
    let mut has_node = false;
    for key in key_specs {
        match key {
            KeySpec::Node(s) if *s == first_slot => {
                has_node = true;
            }
            KeySpec::NodeProp(s, _) if *s == first_slot => {}
            _ => return None,
        }
    }
    if has_node {
        Some((first_slot, false))
    } else if agg_specs.iter().all(|agg| !agg.is_distinct()) {
        Some((first_slot, true))
    } else {
        None
    }
}

pub(super) struct AggregateSink<'a> {
    pub(super) graph: &'a ExecGraph<'a>,
    chain: &'a Chain<'a>,
    params: &'a BTreeMap<String, Value>,
    pub(super) key_specs: Vec<KeySpec>,
    pub(super) agg_specs: Vec<AggSpec>,
    pub(super) storage: SinkStorage,
    bound_nodes: Vec<Option<NodeId>>,
    scratch_keys: Vec<Vec<Option<Value>>>,
    scratch_aggs: Vec<Vec<Option<Value>>>,
    pub(super) scratch_bytes: u64,
    _charge: WorkspaceCharge,
    pub(super) group_retained: RetainedTotal,
    pub(super) group_charge: WorkspaceCharge,
    /// The bindings of the head `MATCH` this sink folded: what PROFILE
    /// reports as the clause's rows when the fold answers it (#1580). A
    /// parallel run's workers each count their own and the coordinator
    /// merges them.
    pub(super) bindings: u64,
}

/// Sync a dynamic [`WorkspaceCharge`] with its [`RetainedTotal`] only when the
/// retained byte total has changed.
#[inline]
pub(super) fn sync_group_charge(
    retained: &RetainedTotal,
    charge: &mut WorkspaceCharge,
) -> Result<()> {
    let total = retained.total();
    if total != charge.bytes() {
        charge.resize_with(|| total)?;
    }
    Ok(())
}

/// Record `count` folded bindings: the test counter and a sink's own
/// `tally`, which PROFILE reports as the head `MATCH`'s rows. A free function
/// over the field so a caller that holds other borrows of its sink can use it.
fn note_bindings(tally: &mut u64, count: u64) {
    note_path_bindings(count);
    *tally = tally.saturating_add(count);
}

impl<'a> AggregateSink<'a> {
    pub(super) fn new(
        graph: &'a ExecGraph<'a>,
        chain: &'a Chain<'a>,
        params: &'a BTreeMap<String, Value>,
        key_specs: Vec<KeySpec>,
        agg_specs: Vec<AggSpec>,
        nslots: usize,
    ) -> Result<Self> {
        let mut group_retained = graph.retain_bytes(0)?;

        let storage = if key_specs.is_empty() {
            group_retained.add_group_landing(
                graph,
                0,
                &[],
                0,
                SeatShape::of::<AggAccum>(agg_specs.len()),
            )?;
            let extra = boxed_distinct_seat_bytes(&agg_specs);
            if extra > 0 {
                group_retained.add_bytes(graph, extra)?;
            }
            SinkStorage::Ungrouped {
                accs: agg_specs.iter().map(AggAccum::new).collect(),
            }
        } else if let Some((slot, needs_post_merge)) = single_node_key_slot(&key_specs, &agg_specs)
        {
            SinkStorage::SingleNode {
                slot,
                needs_post_merge,
                groups: IdMap::default(),
                node_order: Vec::new(),
            }
        } else {
            SinkStorage::General {
                groups: IndexMap::new(),
            }
        };

        let is_single_node = matches!(storage, SinkStorage::SingleNode { .. });
        let mut buf_bytes: u64 = 0;
        let mut scratch_keys = Vec::with_capacity(key_specs.len());
        for key in &key_specs {
            if !is_single_node && matches!(key, KeySpec::NodeProp(_, _)) {
                scratch_keys.push(vec![None; BATCH_ROWS]);
                buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
            } else {
                scratch_keys.push(Vec::new());
            }
        }

        let mut scratch_aggs = Vec::with_capacity(agg_specs.len());
        for agg in &agg_specs {
            match agg {
                AggSpec::CountNodeProp { .. }
                | AggSpec::SumNodeProp { .. }
                | AggSpec::AvgNodeProp { .. }
                | AggSpec::MinNodeProp { .. }
                | AggSpec::MaxNodeProp { .. }
                | AggSpec::CollectNodeProp { .. } => {
                    scratch_aggs.push(vec![None; BATCH_ROWS]);
                    buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
                }
                _ => {
                    scratch_aggs.push(Vec::new());
                }
            }
        }

        let _charge = WorkspaceCharge::retain(buf_bytes)?;
        let group_charge = WorkspaceCharge::retain_with(|| group_retained.total())?;

        Ok(Self {
            graph,
            chain,
            params,
            key_specs,
            agg_specs,
            storage,
            bound_nodes: vec![None; nslots],
            scratch_keys,
            scratch_aggs,
            scratch_bytes: buf_bytes,
            _charge,
            group_retained,
            group_charge,
            bindings: 0,
        })
    }

    #[inline]
    fn sync_group_charge(&mut self) -> Result<()> {
        sync_group_charge(&self.group_retained, &mut self.group_charge)
    }

    /// Release all owned storage and workspace charges held by this sink
    /// (freeing heap buffers before releasing their charges), returning its
    /// key/aggregate specs so a clean replacement can be constructed without
    /// transient 2x peak charges.
    fn into_specs_and_drop(self) -> (Vec<KeySpec>, Vec<AggSpec>) {
        let Self {
            key_specs,
            agg_specs,
            storage,
            scratch_keys,
            scratch_aggs,
            group_charge,
            _charge,
            ..
        } = self;
        drop((storage, scratch_keys, scratch_aggs));
        drop((group_charge, _charge));
        (key_specs, agg_specs)
    }

    pub(super) fn set_bound_nodes(&mut self, bound: Vec<Option<NodeId>>) {
        self.bound_nodes = bound;
    }

    fn record_node_count(&mut self, node: NodeId, count: u128) -> Result<()> {
        let overflow = || relate_core::Error::semantic("count overflow");
        let bindings = u64::try_from(count).map_err(|_| overflow())?;
        let delta = i64::try_from(bindings).map_err(|_| overflow())?;
        note_bindings(&mut self.bindings, bindings);
        let accs = match &mut self.storage {
            SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
            SinkStorage::SingleNode {
                groups, node_order, ..
            } => land_single_node(
                self.graph,
                &self.agg_specs,
                groups,
                node_order,
                &mut self.group_retained,
                node,
            )?,
            SinkStorage::General { .. } => {
                unreachable!("record_node_count only called on Ungrouped or SingleNode storage")
            }
        };
        for acc in accs {
            acc.add_count(delta)?;
        }
        self.sync_group_charge()
    }

    fn record_chunk_count(&mut self, chunk: &MorselChunk, r: usize, count: u64) -> Result<()> {
        let delta =
            i64::try_from(count).map_err(|_| relate_core::Error::semantic("count overflow"))?;
        note_bindings(&mut self.bindings, count);
        let accs = match &mut self.storage {
            SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
            SinkStorage::SingleNode {
                slot,
                groups,
                node_order,
                ..
            } => land_single_node(
                self.graph,
                &self.agg_specs,
                groups,
                node_order,
                &mut self.group_retained,
                chunk.nodes[*slot][r],
            )?,
            SinkStorage::General { groups } => land_general(
                self.graph,
                &self.key_specs,
                &self.agg_specs,
                &self.scratch_keys,
                groups,
                &mut self.group_retained,
                chunk,
                r,
            )?,
        };
        for acc in accs {
            acc.add_count(delta)?;
        }
        self.sync_group_charge()
    }

    fn fetch_key_batches(&mut self, chunk: &MorselChunk) {
        let chunk_len = chunk.len();
        if !matches!(self.storage, SinkStorage::SingleNode { .. }) {
            for (idx, key) in self.key_specs.iter().enumerate() {
                if let KeySpec::NodeProp(slot, prop) = key {
                    self.graph.node_prop_batch(
                        &chunk.nodes[*slot],
                        prop,
                        &mut self.scratch_keys[idx][0..chunk_len],
                    );
                }
            }
        }
    }

    fn fetch_batches(&mut self, chunk: &MorselChunk) {
        let chunk_len = chunk.len();
        self.fetch_key_batches(chunk);
        for (idx, agg) in self.agg_specs.iter().enumerate() {
            let (slot, prop) = match agg {
                AggSpec::CountNodeProp { slot, prop, .. }
                | AggSpec::SumNodeProp { slot, prop, .. }
                | AggSpec::AvgNodeProp { slot, prop, .. }
                | AggSpec::MinNodeProp { slot, prop }
                | AggSpec::MaxNodeProp { slot, prop }
                | AggSpec::CollectNodeProp { slot, prop, .. } => (*slot, prop),
                _ => continue,
            };
            self.graph.node_prop_batch(
                &chunk.nodes[slot],
                prop,
                &mut self.scratch_aggs[idx][0..chunk_len],
            );
        }
    }
}

impl DegreeAggTarget for AggregateSink<'_> {
    fn group_mode(&self) -> AggGroupMode {
        match self.storage {
            SinkStorage::Ungrouped { .. } => AggGroupMode::Ungrouped,
            SinkStorage::SingleNode { slot, .. } => AggGroupMode::SingleNode(slot),
            SinkStorage::General { .. } => AggGroupMode::General,
        }
    }

    fn key_uses_slot(&self, node_slot: usize, rel_slot: usize) -> bool {
        self.key_specs.iter().any(|k| match *k {
            KeySpec::Node(s) | KeySpec::NodeProp(s, _) => s == node_slot,
            KeySpec::Rel(s) => s == rel_slot,
        })
    }

    fn fetch_key_batches(&mut self, chunk: &MorselChunk) {
        AggregateSink::fetch_key_batches(self, chunk);
    }

    fn record_node_count(&mut self, node: NodeId, count: u128) -> Result<()> {
        AggregateSink::record_node_count(self, node, count)
    }

    fn record_chunk_count(&mut self, chunk: &MorselChunk, r: usize, count: u64) -> Result<()> {
        AggregateSink::record_chunk_count(self, chunk, r, count)
    }
}

#[allow(clippy::too_many_arguments)]
fn land_general<'g>(
    graph: &ExecGraph<'_>,
    key_specs: &[KeySpec],
    agg_specs: &[AggSpec],
    scratch_keys: &[Vec<Option<Value>>],
    groups: &'g mut IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>,
    retained: &mut RetainedTotal,
    chunk: &MorselChunk,
    r: usize,
) -> Result<&'g mut [AggAccum]> {
    let mut vals = Vec::with_capacity(key_specs.len());
    for (k_idx, key) in key_specs.iter().enumerate() {
        let val = match key {
            KeySpec::Node(slot) => bind_node_stub(graph, chunk.nodes[*slot][r]),
            KeySpec::Rel(slot) => bind_rel_stub(graph, chunk.rels[*slot][r]),
            KeySpec::NodeProp(_, _) => scratch_keys[k_idx][r].clone().unwrap_or(Value::Null),
        };
        vals.push(val);
    }
    let group_keys: Vec<GroupKey> = vals.iter().map(GroupKey::new).collect();
    if !groups.contains_key(&group_keys) {
        retained.add_group_landing(
            graph,
            groups.len(),
            &group_keys,
            vals.len(),
            SeatShape::of::<AggAccum>(agg_specs.len()),
        )?;
        let extra = boxed_distinct_seat_bytes(agg_specs);
        if extra > 0 {
            retained.add_bytes(graph, extra)?;
        }
    }
    let entry = match groups.entry(group_keys) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let fresh = agg_specs.iter().map(AggAccum::new).collect();
            entry.insert((vals, fresh))
        }
    };
    Ok(entry.1.as_mut_slice())
}

struct FeedCtx<'a> {
    graph: &'a ExecGraph<'a>,
    chain: &'a Chain<'a>,
    params: &'a BTreeMap<String, Value>,
    agg_specs: &'a [AggSpec],
    scratch_aggs: &'a [Vec<Option<Value>>],
}

fn feed_aggs(
    ctx: &FeedCtx<'_>,
    chunk: &MorselChunk,
    r: usize,
    aggs: &mut [AggAccum],
    group_retained: &mut RetainedTotal,
) -> Result<()> {
    for (idx, spec) in ctx.agg_specs.iter().enumerate() {
        match spec {
            AggSpec::CountStar => {
                if let AggAccum::CountStar(n) = &mut aggs[idx] {
                    *n += 1;
                }
            }
            AggSpec::CountNode { slot, .. } => {
                let id = chunk.nodes[*slot][r];
                aggs[idx].offer_node(ctx.graph, id, group_retained)?;
            }
            AggSpec::CountRel { slot, .. } => {
                let id = chunk.rels[*slot][r];
                aggs[idx].offer_rel(ctx.graph, id, group_retained)?;
            }
            AggSpec::CollectNode { slot, .. } => {
                let id = chunk.nodes[*slot][r];
                let stub = bind_node_stub(ctx.graph, id);
                aggs[idx].offer_val(ctx.graph, &stub, group_retained)?;
            }
            AggSpec::CountNodeProp { .. }
            | AggSpec::SumNodeProp { .. }
            | AggSpec::AvgNodeProp { .. }
            | AggSpec::MinNodeProp { .. }
            | AggSpec::MaxNodeProp { .. }
            | AggSpec::CollectNodeProp { .. } => {
                let val = ctx.scratch_aggs[idx][r].as_ref().unwrap_or(&Value::Null);
                aggs[idx].offer_val(ctx.graph, val, group_retained)?;
            }
            AggSpec::CountExpr { expr, .. } => {
                let mut scratch_row = Row::new();
                if let Some(v) = ctx.chain.start.pattern.variable.as_ref() {
                    scratch_row.insert(v.to_string(), bind_node_stub(ctx.graph, chunk.nodes[0][r]));
                }
                for (j, hop) in ctx.chain.hops.iter().enumerate() {
                    if let Some(v) = hop.rel.variable.as_ref() {
                        scratch_row
                            .insert(v.to_string(), bind_rel_stub(ctx.graph, chunk.rels[j][r]));
                    }
                    if let Some(v) = hop.target.pattern.variable.as_ref() {
                        scratch_row.insert(
                            v.to_string(),
                            bind_node_stub(ctx.graph, chunk.nodes[j + 1][r]),
                        );
                    }
                }
                let val = eval(ctx.graph, &scratch_row, expr, ctx.params)?;
                aggs[idx].offer_val(ctx.graph, &val, group_retained)?;
            }
        }
    }
    Ok(())
}

impl MorselSink for AggregateSink<'_> {
    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        let chunk_len = chunk.len();
        if chunk_len == 0 {
            return Ok(());
        }
        self.fetch_batches(chunk);

        let feed_ctx = FeedCtx {
            graph: self.graph,
            chain: self.chain,
            params: self.params,
            agg_specs: &self.agg_specs,
            scratch_aggs: &self.scratch_aggs,
        };

        for r in 0..chunk_len {
            ctx.graph.cancel_tick()?;
            let mut skip = false;
            for (slot, bound) in self.bound_nodes.iter().enumerate() {
                if let Some(target_id) = bound {
                    if chunk.nodes[slot][r] != *target_id {
                        skip = true;
                        break;
                    }
                }
            }
            if skip {
                continue;
            }

            note_bindings(&mut self.bindings, 1);

            let accs = match &mut self.storage {
                SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
                SinkStorage::SingleNode {
                    slot,
                    groups,
                    node_order,
                    ..
                } => land_single_node(
                    self.graph,
                    &self.agg_specs,
                    groups,
                    node_order,
                    &mut self.group_retained,
                    chunk.nodes[*slot][r],
                )?,
                SinkStorage::General { groups } => land_general(
                    self.graph,
                    &self.key_specs,
                    &self.agg_specs,
                    &self.scratch_keys,
                    groups,
                    &mut self.group_retained,
                    chunk,
                    r,
                )?,
            };
            feed_aggs(&feed_ctx, chunk, r, accs, &mut self.group_retained)?;
            sync_group_charge(&self.group_retained, &mut self.group_charge)?;
        }
        Ok(())
    }
}

pub(super) fn extract_bound_nodes(
    chain: &Chain<'_>,
    row: &Row,
    nslots: usize,
) -> Option<Vec<Option<NodeId>>> {
    let mut bound_nodes = vec![None; nslots];
    let mut row_mismatch = false;
    if let Some(var) = chain.start.pattern.variable.as_ref() {
        var.with_str(|s| {
            if let Some(val) = row.get(s) {
                if let Value::Node(n) = val {
                    bound_nodes[0] = Some(n.id);
                } else {
                    row_mismatch = true;
                }
            }
        });
    }
    for (j, hop) in chain.hops.iter().enumerate() {
        if let Some(var) = hop.target.pattern.variable.as_ref() {
            var.with_str(|s| {
                if let Some(val) = row.get(s) {
                    if let Value::Node(n) = val {
                        bound_nodes[j + 1] = Some(n.id);
                    } else {
                        row_mismatch = true;
                    }
                }
            });
        }
    }
    (!row_mismatch).then_some(bound_nodes)
}

fn any_rel_bound(patterns: &[PathPattern], rows: &[Row]) -> bool {
    patterns
        .iter()
        .flat_map(|path| &path.rels)
        .any(|rel| rows.iter().any(|row| rel_variable_row_bound(rel, row)))
}

/// Composable morsel aggregate fold entry point.
pub(crate) fn try_fold_morsel_agg(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    let (graph, rows, params) = (ctx.graph, ctx.rows, ctx.params);
    let (patterns, where_clause, suffix) = (ctx.patterns, ctx.where_clause, ctx.tail);

    if crate::exec::hash_join_cross::cross_clause_hash_join_eligible_and_pays(
        graph,
        rows,
        patterns,
        where_clause,
        params,
    ) {
        return Ok(None);
    }

    let Some(output) = fold_agg_projection(suffix, params) else {
        return Ok(None);
    };

    if any_rel_bound(patterns, rows) {
        return Ok(None);
    }

    if patterns.iter().any(|p| p.has_path_name()) {
        return Ok(None);
    }

    if patterns.iter().any(|p| {
        p.rels.iter().any(|r| r.var_length)
            || p.elements
                .iter()
                .any(|e| matches!(e, relate_ir::PatternElement::Quantified(_)))
    }) {
        return super::gpm::try_fold_gpm_parallel_count(
            graph,
            rows,
            patterns,
            where_clause,
            ctx.match_mode,
            &output,
            params,
        );
    }

    if patterns.len() == 2
        && patterns
            .iter()
            .all(|p| p.rels.is_empty() && p.nodes.len() == 1)
    {
        let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
        return super::morsel_agg_zero_hop_cartesian::try_fold_zero_hop_cartesian_count(
            graph,
            rows,
            (&patterns[0], &patterns[1]),
            &conjuncts,
            &output,
            params,
        );
    }

    let (hop_count, is_comma) = match patterns.len() {
        1 => (patterns[0].rels.len(), false),
        2 => (2, true),
        _ => return Ok(None),
    };
    if hop_count > 2 {
        return Ok(None);
    }
    if hop_count == 2 || is_comma {
        // 2-hop / comma patterns only take Count aggregates; others fall through to matcher
        if output.items.iter().any(|item| {
            if !crate::eval::is_agg_expr(&item.expr) {
                return false;
            }
            match &item.expr {
                Expr::CountStar => false,
                Expr::Function { name, .. } => {
                    name.with_str(classify_aggregate) != Some(AggregateKind::Count)
                }
                _ => true,
            }
        }) {
            return Ok(None);
        }
    }

    let single_pattern: Option<PathPattern> = match patterns.len() {
        1 => {
            let unrolled = matcher::chain_spelling(patterns);
            unrolled.first().cloned()
        }
        2 => super::kernels::matcher::merge_two_one_hop_patterns(patterns),
        _ => None,
    };
    let Some(path) = single_pattern else {
        return Ok(None);
    };

    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    if hop_count == 0 {
        return super::morsel_agg_zero_hop::try_fold_zero_hop(
            graph, rows, &path, &conjuncts, &output, params,
        );
    }
    let mut driving_split = None;
    let chain = if let Some(chain) =
        matcher::compile_chain_in_scope(&path, &conjuncts, ctx.value_scope)
    {
        chain
    } else if let Some(split) =
        super::morsel_agg_driving::split_driving_start_eqs(&path, &conjuncts, ctx.value_scope, rows)
    {
        driving_split = Some(split);
        let split_ref = driving_split.as_ref().expect("set immediately above");
        let Some(chain) = matcher::compile_chain_in_scope(
            &split_ref.stripped_path,
            &split_ref.stripped_conjuncts,
            ctx.value_scope,
        ) else {
            return Ok(None);
        };
        chain
    } else {
        return Ok(None);
    };
    // If an entering row from a prior clause already binds a HopExists target
    // variable, that target is correlated rather than fresh — decline cleanly.
    if let Some(row) = rows.first() {
        if chain.cross_filters.iter().any(|f| {
            matches!(
                f,
                matcher::CrossSlotFilter::HopExists { target, .. }
                    if target
                        .pattern
                        .variable
                        .as_ref()
                        .is_some_and(|v| v.with_str(|s| row.contains_key(s)))
            )
        }) {
            return Ok(None);
        }
    }

    let mut key_specs = Vec::new();
    let mut agg_specs = Vec::new();
    let mut ranks = Vec::with_capacity(output.items.len());

    for item in output.items {
        if crate::eval::is_agg_expr(&item.expr) {
            let Some(spec) = classify_agg(&chain, &item.expr) else {
                return Ok(None);
            };
            ranks.push(Rank::Agg(agg_specs.len()));
            agg_specs.push(spec);
        } else {
            let Some(spec) = classify_key(&chain, &item.expr) else {
                return Ok(None);
            };
            ranks.push(Rank::Key(key_specs.len()));
            key_specs.push(spec);
        }
    }

    let nslots = chain.hops.len() + 1;
    let mut sink = AggregateSink::new(graph, &chain, params, key_specs, agg_specs, nslots)?;

    if rows.is_empty() {
        let out = match sink.storage {
            SinkStorage::Ungrouped { accs, .. } => {
                vec![finish_accum_row(output.items, &ranks, &[], accs)?]
            }
            SinkStorage::SingleNode { .. } | SinkStorage::General { .. } => Vec::new(),
        };
        return Ok(Some(finish_folded_rows(graph, &output, out)?.matched(0)));
    }

    let exec_ctx = ExecCtx::new(graph, params).with_value_scope(ctx.value_scope);

    if let Some(split) = driving_split.as_ref() {
        let (starts, _charge) = super::morsel_agg_driving::resolve_driving_starts(
            graph,
            &path.nodes[0],
            &conjuncts,
            &split.driving_eqs,
            rows,
            params,
        )?;
        super::morsel_agg_driving::run_bound_starts(exec_ctx, &chain, starts, nslots, &mut sink)?;
    } else if let [row] = rows {
        if let Some(bound_nodes) = extract_bound_nodes(&chain, row, nslots) {
            let compiled_slice = std::slice::from_ref(&path);
            let residual = Residual {
                conjuncts: &conjuncts,
                scope: &match_scope(graph, row, compiled_slice),
            };
            let can_parallel = sink.agg_specs.iter().all(AggSpec::is_parallel_mergeable);
            let degree_plan = sink
                .agg_specs
                .iter()
                .all(AggSpec::is_pure_count)
                .then(|| MorselAggDegreePlan::prove(exec_ctx, &chain, &sink, &bound_nodes))
                .flatten();

            let completed_via_degree = if let Some(plan) = degree_plan {
                let valid = super::morsel_agg_parallel::run_morsel_agg_degree_plan(
                    exec_ctx,
                    &chain,
                    &residual,
                    &bound_nodes,
                    plan,
                    can_parallel && super::parallel::can_run_parallel(graph),
                    &mut sink,
                )?;
                if !valid {
                    let (key_specs, agg_specs) = sink.into_specs_and_drop();
                    sink = AggregateSink::new(graph, &chain, params, key_specs, agg_specs, nslots)?;
                }
                valid
            } else {
                false
            };

            if !completed_via_degree {
                let ran_parallel = can_parallel
                    && super::morsel_agg_parallel::try_run_morsel_agg_general_parallel(
                        exec_ctx,
                        &chain,
                        &residual,
                        &bound_nodes,
                        &mut sink,
                    )?;
                if !ran_parallel {
                    let starts = if let Some(start_id) = bound_nodes[0] {
                        vec![start_id]
                    } else {
                        scan_segment(exec_ctx, &chain.start, &residual)?
                    };
                    if !starts.is_empty() {
                        let mut runner = PipelineRunner::new(exec_ctx, &chain)?;
                        sink.set_bound_nodes(bound_nodes);
                        runner.execute(&starts, &chain.start, &mut sink)?;
                    }
                }
            }
        }
    } else if let Some((starts, _charge)) =
        super::morsel_agg_driving::collect_slot0_bound_starts(&chain, rows, nslots)?
    {
        super::morsel_agg_driving::run_bound_starts(exec_ctx, &chain, starts, nslots, &mut sink)?;
    } else {
        let mut runner = PipelineRunner::new(exec_ctx, &chain)?;
        for row in rows {
            let Some(bound_nodes) = extract_bound_nodes(&chain, row, nslots) else {
                continue;
            };
            let starts = if let Some(start_id) = bound_nodes[0] {
                vec![start_id]
            } else {
                let compiled_slice = std::slice::from_ref(&path);
                let residual = Residual {
                    conjuncts: &conjuncts,
                    scope: &match_scope(graph, row, compiled_slice),
                };
                scan_segment(exec_ctx, &chain.start, &residual)?
            };
            if starts.is_empty() {
                continue;
            }
            sink.set_bound_nodes(bound_nodes);
            runner.execute(&starts, &chain.start, &mut sink)?;
        }
    }

    let AggregateSink {
        storage,
        mut group_retained,
        mut group_charge,
        key_specs,
        agg_specs,
        bindings,
        ..
    } = sink;

    let out: Vec<Row> = match storage {
        SinkStorage::Ungrouped { accs } => {
            vec![finish_accum_row(output.items, &ranks, &[], accs)?]
        }
        SinkStorage::SingleNode {
            needs_post_merge,
            groups,
            node_order,
            ..
        } => {
            let mut rows = Vec::new();
            finish_single_node(
                graph,
                output.items,
                &ranks,
                &key_specs,
                agg_specs.len(),
                needs_post_merge,
                groups,
                node_order,
                &mut group_retained,
                &mut group_charge,
                &mut rows,
            )?;
            rows
        }
        SinkStorage::General { groups } => {
            let mut rows = Vec::new();
            push_finished_group_rows(output.items, &ranks, groups.into_values(), &mut rows)?;
            rows
        }
    };

    Ok(Some(
        finish_folded_rows(graph, &output, out)?.matched(bindings),
    ))
}
