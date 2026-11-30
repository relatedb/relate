//! Streaming probe fan-out and candidate expansion for HashJoin.

use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use relate_core::{NodeId, Result};
use relate_ir::PathPattern;
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{RelFilter, UsedRels, WalkLadder};
use crate::row::{Row, RowRung};
use crate::UsedSet;

use crate::exec::expand::{match_node, PathMatch};
use crate::exec::far_probe::FarProbe;
use crate::exec::profiling::count_hash_join;
use crate::exec::pushdown::{residual_ok, Residual};
use crate::exec::rider::BindingSink;
use crate::exec::WalkTallies;

use super::index::{BuildTable, HashIndex, JoinKey};
use super::predicate_spec;
use super::row_join_key;
use super::semi_mask::SemiMask;

pub(super) enum PendingProbe {
    Multiplicity {
        b_row: Row,
        remaining: u64,
    },
    Rows {
        b_row: Row,
        b_used: UsedSet,
        key: JoinKey,
        next_idx: usize,
    },
}

/// Streaming probe fan-out: streams candidate by candidate, merging matching rows directly
/// into the output batch stream without retaining an unbounded buffer of side B rows.
pub(super) struct HashFanOut<'a, 'r> {
    pub(super) ctx: ExecCtx<'a>,
    pub(super) index: HashIndex<'r>,
    pub(super) semi_mask: Rc<SemiMask>,
    pub(super) join_vars: Vec<&'r SmallName>,
    pub(super) merge: HashMerge,
    pub(super) residual: &'r Residual<'r>,
    pub(super) base_row: Row,
    pub(super) candidates: std::vec::IntoIter<NodeId>,
    pub(super) pending: VecDeque<PendingProbe>,
    pub(super) pending_charge: relate_core::tokens::WorkspaceCharge,
    pub(super) probe: FarProbe,
    pub(super) pattern: &'r PathPattern,
    pub(super) rel_filters: Vec<RelFilter>,
    pub(super) rel_seek: Option<relate_core::RelId>,
    pub(super) ladder: WalkLadder,
    pub(super) start_k: usize,
    pub(super) spec: predicate_spec::WalkSpec,
    pub(super) probe_rows: u64,
    pub(super) finished: bool,
}

impl Drop for HashFanOut<'_, '_> {
    fn drop(&mut self) {
        count_hash_join(crate::metrics::HashJoinCounters {
            build_rows: self.index.slots as u64,
            probe_rows: self.probe_rows,
            semi_mask_rejected: self.semi_mask.rejected(),
        });
    }
}

impl Iterator for HashFanOut<'_, '_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Err(err) = self.ctx.graph.cancel_tick() {
                self.finished = true;
                return Some(Err(err));
            }
            while let Some(front) = self.pending.front_mut() {
                match front {
                    PendingProbe::Multiplicity { b_row, remaining } => {
                        if *remaining > 0 {
                            *remaining -= 1;
                            let row = b_row.clone();
                            if *remaining == 0 {
                                self.pending.pop_front();
                                if self.pending.is_empty() {
                                    self.pending_charge =
                                        relate_core::tokens::WorkspaceCharge::empty();
                                }
                            }
                            return Some(Ok(row));
                        } else {
                            self.pending.pop_front();
                            if self.pending.is_empty() {
                                self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                            }
                        }
                    }
                    PendingProbe::Rows {
                        b_row,
                        b_used,
                        key,
                        next_idx,
                    } => {
                        let BuildTable::Rows(by_key) = &self.index.table else {
                            unreachable!();
                        };
                        let Some(a_entries) = by_key.get(key) else {
                            self.pending.pop_front();
                            if self.pending.is_empty() {
                                self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                            }
                            continue;
                        };
                        while *next_idx < a_entries.len() {
                            let (a_row, a_used) = a_entries[*next_idx];
                            *next_idx += 1;
                            if !a_used.is_disjoint(b_used) {
                                continue;
                            }
                            let mut merged = a_row.clone();
                            merged.stamp(
                                &self.merge.rung,
                                self.merge
                                    .fresh_slots
                                    .iter()
                                    .map(|&s| b_row.values()[s].clone()),
                            );
                            for &s in &self.merge.bound_slots {
                                merged.insert(
                                    self.merge.b_names[s].clone(),
                                    b_row.values()[s].clone(),
                                );
                            }
                            match residual_ok(
                                self.ctx.graph,
                                &merged,
                                self.ctx.params,
                                self.residual,
                            ) {
                                Ok(true) => return Some(Ok(merged)),
                                Ok(false) => continue,
                                Err(err) => return Some(Err(err)),
                            }
                        }
                        self.pending.pop_front();
                        if self.pending.is_empty() {
                            self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                        }
                    }
                }
            }

            if self.finished {
                return None;
            }
            let Some(cand) = self.candidates.next() else {
                self.finished = true;
                return None;
            };

            if let Err(err) = self.expand_candidate(cand) {
                self.finished = true;
                return Some(Err(err));
            }
        }
    }
}

impl HashFanOut<'_, '_> {
    fn expand_candidate(&mut self, cand: NodeId) -> Result<()> {
        self.ctx.graph.cancel_tick()?;
        let tallies = WalkTallies::default();
        let pm = PathMatch {
            graph: self.ctx.graph,
            path: self.pattern,
            params: self.ctx.params,
            residual: self.residual,
            probe: &self.probe,
            rel_seek: self.rel_seek,
            spec: &self.spec,
            ladder: &self.ladder,
            tallies: &tallies,
            rel_filters: &self.rel_filters,
        };

        let mut sink = HashProbeSink {
            index: &self.index,
            join_vars: &self.join_vars,
            residual: self.residual,
            params: self.ctx.params,
            pending: &mut self.pending,
            pending_charge: &mut self.pending_charge,
            probe_rows: &mut self.probe_rows,
        };

        if self.start_k == 0 {
            match_node(
                &pm,
                0,
                self.base_row.clone(),
                UsedRels::default(),
                Some(cand),
                &mut sink,
            )
        } else {
            let k = self.start_k;
            let np = &self.pattern.nodes[k];
            let gate = self.spec.gate_spec(np, &self.base_row);
            if !predicate_spec::candidate_ok(self.ctx.graph, gate, cand)? {
                return Ok(());
            }
            if !predicate_spec::admit(
                self.ctx.graph,
                gate,
                cand,
                np,
                &self.base_row,
                self.ctx.params,
            )? {
                return Ok(());
            }
            let mut row2 = self.base_row.clone();
            let node_rung = &self.ladder.node[k];
            if !crate::pattern_walk::bind_pattern_node(
                self.ctx.graph,
                &mut row2,
                np,
                cand,
                k,
                self.pattern.has_path_name(),
                node_rung,
            ) {
                return Ok(());
            }
            let ready = crate::exec::pushdown::ready_conjuncts(
                self.residual,
                &self.base_row,
                np.variable.as_ref(),
                self.spec.settled_conjuncts(),
            );
            if !crate::exec::pushdown::conjuncts_hold(
                self.ctx.graph,
                &row2,
                &ready,
                self.ctx.params,
            )? {
                return Ok(());
            }
            crate::ctx::phase_walk(|| {
                crate::exec::pivot::match_backward(
                    &pm,
                    k,
                    k,
                    cand,
                    row2,
                    UsedRels::default(),
                    &mut sink,
                )
            })
        }
    }
}

struct HashProbeSink<'s, 'a, 'r> {
    index: &'s HashIndex<'r>,
    join_vars: &'s [&'r SmallName],
    residual: &'r Residual<'r>,
    params: &'a BTreeMap<String, relate_core::Value>,
    pending: &'s mut VecDeque<PendingProbe>,
    pending_charge: &'s mut relate_core::tokens::WorkspaceCharge,
    probe_rows: &'s mut u64,
}

impl BindingSink for HashProbeSink<'_, '_, '_> {
    fn offer(&mut self, graph: &ExecGraph<'_>, b_row: Row, used: &UsedRels) -> Result<()> {
        *self.probe_rows += 1;
        let key = row_join_key(&b_row, self.join_vars);
        match &self.index.table {
            BuildTable::Rows(by_key) => {
                if by_key.contains_key(&key) {
                    self.pending.push_back(PendingProbe::Rows {
                        b_row,
                        b_used: used.to_set(),
                        key,
                        next_idx: 0,
                    });
                    self.pending_charge.resize_with(|| {
                        crate::workspace::buffer_bytes(
                            self.pending.len(),
                            std::mem::size_of::<PendingProbe>() as u64,
                        )
                    })?;
                }
            }
            BuildTable::Multiplicity(counts) => {
                if let Some(&count) = counts.get(&key) {
                    if count > 0 && residual_ok(graph, &b_row, self.params, self.residual)? {
                        self.pending.push_back(PendingProbe::Multiplicity {
                            b_row,
                            remaining: count,
                        });
                        self.pending_charge.resize_with(|| {
                            crate::workspace::buffer_bytes(
                                self.pending.len(),
                                std::mem::size_of::<PendingProbe>() as u64,
                            )
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    fn halted(&self) -> bool {
        false
    }

    fn id_order_saturated(&self, _var: &relate_names::SmallName) -> bool {
        false
    }
}

/// Merged-row schema mapping.
pub(super) struct HashMerge {
    pub(super) rung: RowRung,
    pub(super) fresh_slots: Vec<usize>,
    pub(super) bound_slots: Vec<usize>,
    pub(super) b_names: Vec<String>,
}

pub(super) fn merged_schema(a_names: &[String], b_names: &[String]) -> HashMerge {
    let mut merged_names = a_names.to_vec();
    let mut fresh_slots = Vec::new();
    let mut bound_slots = Vec::new();
    for (slot, name) in b_names.iter().enumerate() {
        if a_names.iter().any(|bound| bound == name) {
            bound_slots.push(slot);
        } else {
            fresh_slots.push(slot);
            merged_names.push(name.clone());
        }
    }
    HashMerge {
        rung: RowRung::from_names(&merged_names),
        fresh_slots,
        bound_slots,
        b_names: b_names.to_vec(),
    }
}
