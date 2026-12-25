//! The frontier run's guard memo (LABS-1478): the per-state memo the
//! frontier BFS and the re-arrival search share — an NFA state's guards
//! are a pure function of the node over the run's fixed view (the
//! empty row, the stage's parameters), so one [`NodeMemo`] per guarded
//! state answers each (state, node) pair once per run once warm. Errors
//! are never remembered; an unguarded state never reaches the memo.
//! The run's guard bundle that answers through it is
//! [`RunGuards`](super::guard::RunGuards).

use std::cell::RefCell;
use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};

use super::nfa::FrontierNfa;
use crate::exec::candidates::node_ok;
use crate::exec::kernels::memo::{MemoPolicy, NodeMemo};
use crate::graph::{LabelSetBitmap, NodeReadGuard};
use crate::metrics::MemoCounters;
use crate::overlay::ExecGraph;
use crate::row::Row;

/// One run's guard memos, one per automaton state, behind interior
/// mutability so the read-only guard bundles can answer through them.
pub(crate) struct StateMemos {
    memos: RefCell<Vec<NodeMemo>>,
    /// Lazily compiled per-state static-label bitmaps (`Some(bitmap)` when
    /// every guard on that state is a pure static-label check with no property
    /// map or inline `WHERE`), enabling O(1) label checks under a held
    /// [`NodeReadGuard`].
    bitmaps: RefCell<Option<Vec<Option<LabelSetBitmap>>>>,
}

impl Drop for StateMemos {
    /// Fold the run's memos into the PROFILE total (ADR-0654), summed over
    /// the automaton's states, when a PROFILE arm is armed; otherwise no
    /// memo is read.
    fn drop(&mut self) {
        let memos = self.memos.get_mut();
        crate::exec::record_memos(|| {
            let mut sum = MemoCounters::default();
            for memo in memos.iter() {
                sum += memo.stats().counters();
            }
            sum
        });
    }
}

impl StateMemos {
    /// Empty memos for an automaton of `states` states: no table is
    /// allocated until a state's memo is warm.
    pub(crate) fn new(graph: &ExecGraph<'_>, states: usize) -> Self {
        let live = graph.memo_live();
        Self {
            memos: RefCell::new(
                (0..states)
                    .map(|_| NodeMemo::new(MemoPolicy::moderate(&live), live.clone()))
                    .collect(),
            ),
            bitmaps: RefCell::new(None),
        }
    }

    fn ensure_bitmaps(&self, graph: &ExecGraph<'_>, nfa: &FrontierNfa) {
        let mut slot = self.bitmaps.borrow_mut();
        if slot.is_some() {
            return;
        }
        let interner = graph.base().interner();
        let compiled = nfa
            .state_guards
            .iter()
            .map(|guards| {
                if guards.is_empty() {
                    return None;
                }
                let mut required = Vec::new();
                for guard in guards {
                    if guard.properties.is_some()
                        || guard.where_clause.is_some()
                        || guard.label_expr.is_some()
                    {
                        return None;
                    }
                    for (lbl, tok) in &guard.labels {
                        let lid = match *tok {
                            relate_names::Token::Id(id) => Some(id),
                            relate_names::Token::Absent => None,
                            relate_names::Token::Unresolved => {
                                lbl.with_str(|s| graph.base().interned_label_id(s))
                            }
                        };
                        let Some(id) = lid else {
                            return Some(LabelSetBitmap::compile(interner, &[], &[], true));
                        };
                        if !required.contains(&id) {
                            required.push(id);
                        }
                    }
                }
                Some(LabelSetBitmap::compile(interner, &required, &[], false))
            })
            .collect();
        *slot = Some(compiled);
    }

    /// Answer `state`'s guard under an already-held [`NodeReadGuard`] when
    /// `state` has no guards or pure static-label guards (`Some(Ok(bool))`),
    /// returning `None` when `state` requires full `node_ok` evaluation.
    pub(crate) fn state_admits_with_guard(
        &self,
        graph: &ExecGraph<'_>,
        nfa: &FrontierNfa,
        nodes: &NodeReadGuard<'_>,
        ts: u64,
        state: u32,
        node: NodeId,
    ) -> Option<Result<bool>> {
        let guards = &nfa.state_guards[state as usize];
        if guards.is_empty() {
            return Some(Ok(true));
        }
        self.ensure_bitmaps(graph, nfa);
        let bitmaps = self.bitmaps.borrow();
        let bitmap = bitmaps.as_ref()?.get(state as usize)?.as_ref()?;
        Some(
            self.memos.borrow_mut()[state as usize]
                .answer(graph, node, || Ok(nodes.admits_bitmap_at(node, ts, bitmap))),
        )
    }

    /// Whether `node` satisfies every guard `nfa` carries at `state`: the
    /// one per-state admission policy both runners share. An unguarded
    /// state is `Ok(true)` without a read or a memo; otherwise the verdict
    /// is remembered, or the guards' own `node_ok` conjunction over the
    /// empty row and `params`. A failing guard is a plain `false`; a guard
    /// whose evaluation errors is the error, never a rejection (the walker
    /// aborts on the same evaluation).
    pub(crate) fn state_admits(
        &self,
        graph: &ExecGraph<'_>,
        nfa: &FrontierNfa,
        params: &BTreeMap<String, Value>,
        state: u32,
        node: NodeId,
    ) -> Result<bool> {
        let guards = &nfa.state_guards[state as usize];
        if guards.is_empty() {
            return Ok(true);
        }
        self.memos.borrow_mut()[state as usize].answer(graph, node, || {
            let row = Row::new();
            for guard in guards {
                if !node_ok(graph, node, guard, &row, params)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }
}
