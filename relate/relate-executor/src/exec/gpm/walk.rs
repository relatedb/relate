//! The GPM walk machine (ADR-0758): the one explicit-stack driver that
//! replaced the engine's three recursive walks — the element walk, the
//! var-length relationship DFS, and the quantified repetition DFS. One
//! `Vec<Frame>` holds every activation: a [`Frame::Step`] per element-walk
//! position, a [`Frame::Rel`] per hop level of a var-length relationship
//! (its neighbor cursor and the hop-undo record), a [`Frame::Qpp`] per
//! repetition level of a quantified group (its group accumulators,
//! inlined reduces, and trail truncation marks). The native call stack is
//! O(pattern size) — independent of hops, repetitions and graph size, the
//! stack-safety invariant every walk engine now carries (a per-hop or
//! per-repetition recursion in a walk engine is a defect, ADR-0758 §4).
//!
//! Parity is the machine's contract: it enumerates identically to the
//! recursive walks it replaced — the same sink-call order (row order, cap
//! halts, probe answers), the same admission and predicate call points,
//! the same PROFILE tallies — pinned by the golden order/count tests in
//! `walk_order_tests.rs` and by the GPM and differential suites.
//!
//! The machine's vocabulary splits by home, the family's established
//! shape: this module owns the driver, the frame vocabulary (the
//! [`RelLevel`]/[`QppLevel`] payloads) and the Step and Rel arms; `qpp.rs`
//! owns the quantified arm — the expansion's preparation, the repetition
//! level's entry, the body-end descent, and the finish protocol — as
//! functions over the machine's frame stack, beside the reduce machinery
//! they read. The element slots the machine walks (each pattern element
//! fused with its resolved filter) are `GpmFilters`'s — built in the one
//! resolve walk, borrowed whole. The rebinding and accept policies both
//! arms read (`gpm_bind_node`/`gpm_bind_rel`, `gpm_accept_node` and its
//! target spelling, the clone-free early reject
//! `target_rejects_before_clone`) are `bind.rs`'s — the family's lowest
//! shared tier; the rel arm's hop-undo pairing (`GpmState::push_hop` /
//! `HopFrame::pop`) is the parent module's.

use std::sync::Arc;

use relate_core::tokens::{workspace_accounting, WorkspaceCharge};
use relate_ir::{NodePattern, QuantifiedPathPattern, RelPattern};

use crate::graph::PeerHop;
use crate::overlay::HopCursor;

use super::*;

/// Which element sequence a frame walks: the pattern's top level, or the
/// body of the one active quantified group. A body names its table by
/// index into the machine's [`GpmFilters`] body tables (so a frame carries
/// no borrow of them) and its owning repetition level by frame index — a
/// body's frames sit between that level and any deeper repetition level,
/// and the body's end finds its owner by that index.
#[derive(Clone, Copy)]
pub(super) enum Seq {
    /// The pattern's top-level elements.
    Top,
    /// The body of the one active quantified group: its body table's
    /// index in the machine's [`GpmFilters`] body tables, and the frame
    /// index of the [`Frame::Qpp`] level that is enumerating it.
    Body { body: usize, owner: usize },
}

/// Expansion-invariant metadata carried across all hop levels of one
/// var-length relationship expansion.
#[derive(Clone, Copy)]
pub(super) struct RelExpansion<'a> {
    pub(super) seq: Seq,
    pub(super) rel: &'a RelPattern,
    pub(super) filter: &'a RelFilter,
    pub(super) target: Option<&'a NodePattern>,
    pub(super) continue_at: usize,
    pub(super) bounds: (u32, u32),
    pub(super) base: usize,
}

impl<'a> RelExpansion<'a> {
    fn stop_completion(self, gctx: &GpmCtx<'_>) -> Completion {
        gctx.completion_at(self.seq, self.continue_at)
    }

    fn admission_completion(self, gctx: &GpmCtx<'_>) -> Completion {
        if !defers_inline(self.rel) {
            return Completion::Complete;
        }
        let at = match self.target {
            Some(_) => self
                .continue_at
                .checked_sub(1)
                .expect("an expansion with a target continues past it"),
            None => self.continue_at,
        };
        gctx.completion_at(self.seq, at)
    }
}

pub(super) struct RelLevel<'a> {
    pub(super) exp: RelExpansion<'a>,
    pub(super) hops: u32,
    pub(super) phase: RelPhase<'a>,
    pub(super) opened_by: Option<HopFrame>,
    pub(super) charge: u64,
}

impl<'a> RelLevel<'a> {
    pub(super) fn descended(
        exp: RelExpansion<'a>,
        hops: u32,
        opened_by: Option<HopFrame>,
        state: GpmState,
    ) -> Self {
        let charge = gpm_state_bytes(&state);
        RelLevel {
            exp,
            hops,
            phase: RelPhase::Entry(state),
            opened_by,
            charge,
        }
    }

    pub(super) fn seeded(
        seq: Seq,
        rel: &'a RelPattern,
        filter: &'a RelFilter,
        tail: (Option<&'a NodePattern>, usize),
        bounds: (u32, u32),
        base: usize,
        state: GpmState,
    ) -> Self {
        let charge = gpm_state_bytes(&state);
        RelLevel {
            exp: RelExpansion {
                seq,
                rel,
                filter,
                target: tail.0,
                continue_at: tail.1,
                bounds,
                base,
            },
            hops: 0,
            phase: RelPhase::Entry(state),
            opened_by: None,
            charge,
        }
    }
}

/// The expansion-invariant half of one repetition level — everything a
/// quantified expansion fixes for all its levels: the group's QPP and
/// body table, the stop's continuation and target, the resolved
/// repetition ceiling (the group's written max, or the GPM engine's
/// unbounded ceiling, `GpmCtx::unbounded_dfs_cap`, for an unbounded
/// group — the floor reads `qpp.min` directly, one spelling of the
/// fact), the pre-bound group lists captured once at the expansion's
/// entry (the legacy exact-trail pins), and the group's classified
/// predicates (ADR-0754: the eager gate each hop, the deferred ride
/// every accepted state). Carried whole from parent to child, so no
/// level re-spells it.
#[derive(Clone)]
pub(super) struct QppExpansion<'a> {
    pub(super) qpp: &'a QuantifiedPathPattern,
    /// The group's body table, by the caller's [`GpmFilters`] body index
    /// — the body walk's element sequence.
    pub(super) body: usize,
    pub(super) target: Option<&'a NodePattern>,
    /// Where the walk continues in the top-level sequence on an accepted
    /// stop.
    pub(super) continue_at: usize,
    pub(super) max: u32,
    /// The pins are shared by every level — a derived clone is one Arc
    /// bump, never a copy of the map.
    pub(super) prebound: Arc<BTreeMap<String, Value>>,
    /// The group's classified predicates, shared by every level the same
    /// way — one Arc bump.
    pub(super) predicates: Arc<super::GroupPredicates>,
}

/// One repetition level of a quantified group expansion — the recursive
/// `gpm_qpp_dfs` activation's whole state: the expansion-invariant half
/// ([`QppExpansion`]) plus this level's own count, accumulators, reduce
/// folds and trail. `trail` is the pattern-level walk state this level
/// mutates per iteration, `None` exactly while the child level above
/// holds it; `marks` is where the trail's node and rel slices truncate
/// when that child returns (the lengths the trail had when this level
/// was pushed — every iteration's extend returns to it, the recursive
/// descent's record-and-truncate). `parent` names the frame a descent
/// pushed this level from — `None` for a step-seeded level, whose trail
/// dies with the expansion exactly as the recursion's nested call's
/// state did.
pub(super) struct QppLevel<'a> {
    pub(super) parent: Option<usize>,
    pub(super) expansion: QppExpansion<'a>,
    pub(super) count: u32,
    pub(super) reduces: Vec<qpp::BranchReduce<'a>>,
    pub(super) marks: (usize, usize),
    pub(super) phase: QppPhase,
    pub(super) charge: u64,
}

impl<'a> QppLevel<'a> {
    /// One level descended from `parent`'s: the expansion-invariant half
    /// carried whole (one clone), the level's own state the caller's.
    /// The `owner` is the frame index the descent runs from — the child
    /// returns its trail there when it finishes. The child's count and
    /// truncation marks are derived here from the parent and the trail,
    /// never passed beside them — the truncation point cannot disagree
    /// with the trail it is built from.
    pub(super) fn descended(
        parent: &Self,
        owner: usize,
        reduces: Vec<qpp::BranchReduce<'a>>,
        qtrail: QppTrail,
    ) -> Self {
        let marks = (qtrail.trail.nodes.len(), qtrail.trail.rels.len());
        let charge = gpm_state_bytes(&qtrail.trail);
        QppLevel {
            parent: Some(owner),
            expansion: parent.expansion.clone(),
            count: parent.count + 1,
            reduces,
            marks,
            phase: QppPhase::Entry(qtrail),
            charge,
        }
    }
}

/// One activation of the walk — the explicit-stack spelling of what the
/// recursive engine held in native frames (ADR-0758 §1). A frame is
/// pushed by the arm that consumes it and popped by the driver when its
/// work is done; only the top frame runs.
pub(super) enum Frame<'a> {
    /// One element-walk position: process `seq`'s element at `index`
    /// against `state` — the recursive `gpm_walk_elements` activation.
    /// A node element's accept advances `index` in place; a relationship
    /// or quantified element pops this frame and pushes its expansion
    /// seeded with the state; the sequence's end is the terminal (the
    /// pattern's sink, or the quantified arm's body-end descent).
    Step {
        seq: Seq,
        index: usize,
        state: GpmState,
        charge: u64,
    },
    /// One [`RelLevel`] hop level — the rel arm's frame.
    Rel(RelLevel<'a>),
    /// One [`QppLevel`] repetition level — the quantified arm's frame.
    Qpp(QppLevel<'a>),
}

pub(super) enum RelPhase<'a> {
    Entry(GpmState),
    Armed(GpmState),
    Loop {
        state: GpmState,
        cursor: HopCursor<'a>,
    },
    WaitingChild {
        cursor: HopCursor<'a>,
    },
}

impl RelPhase<'_> {
    pub(super) fn state(&self) -> Option<&GpmState> {
        match self {
            RelPhase::Entry(state) | RelPhase::Armed(state) | RelPhase::Loop { state, .. } => {
                Some(state)
            }
            RelPhase::WaitingChild { .. } => None,
        }
    }
}

/// Helper returning the exact heap capacity in bytes of a vector.
#[inline]
pub(super) fn vec_cap_bytes<T>(v: &Vec<T>) -> u64 {
    crate::memory::vec_heap_exact(v.capacity(), std::mem::size_of::<T>() as u64)
}

pub(super) fn gpm_state_bytes(state: &GpmState) -> u64 {
    let mut bytes = vec_cap_bytes(&state.nodes);
    bytes = bytes.saturating_add(vec_cap_bytes(&state.rels));
    bytes = bytes.saturating_add(crate::workspace::buffer_bytes(
        state.used.len(),
        std::mem::size_of::<relate_core::RelId>() as u64,
    ));
    bytes = bytes.saturating_add(crate::workspace::row_landing_bytes(state.row.values()));
    bytes
}

fn meter_retained_bytes(frames: &Vec<Frame<'_>>, meter: &WalkMeter) -> u64 {
    vec_cap_bytes(frames).saturating_add(meter.total_bytes())
}

#[cfg(any(test, debug_assertions))]
fn scan_frames_state_bytes(frames: &[Frame<'_>]) -> u64 {
    frames.iter().map(Frame::charge).sum()
}

/// A quantified group accumulator list with recorded per-value charges.
#[derive(Clone, Default)]
pub(super) struct ChargedList {
    pub(super) values: Vec<Value>,
    pub(super) charges: Vec<u64>,
}

/// The mutable walk state and accumulated group lists passed linearly down
/// and up the repetition levels of a quantified group expansion. Carried
/// inside [`QppPhase::{Entry, Armed, Body}`] so [`QppPhase::WaitingChild`]
/// holds neither, making accumulator desync unrepresentable.
pub(super) struct QppTrail {
    pub(super) trail: GpmState,
    pub(super) lists: Vec<(Arc<str>, ChargedList)>,
    elements_heap: u64,
}

impl QppTrail {
    pub(super) fn new(trail: GpmState, lists: Vec<(Arc<str>, ChargedList)>) -> Self {
        QppTrail {
            trail,
            lists,
            elements_heap: 0,
        }
    }

    pub(super) fn push_value(&mut self, list_idx: usize, val: Value) {
        let charge = if workspace_accounting() {
            crate::workspace::owned_heap(&val)
        } else {
            0
        };
        self.elements_heap = self.elements_heap.saturating_add(charge);
        let list = &mut self.lists[list_idx].1;
        list.values.push(val);
        list.charges.push(charge);
    }

    pub(super) fn truncate_lists(&mut self, target_len: usize) {
        for (_, list) in &mut self.lists {
            if list.values.len() > target_len {
                for &charge in &list.charges[target_len..] {
                    self.elements_heap = self.elements_heap.saturating_sub(charge);
                }
                list.values.truncate(target_len);
                list.charges.truncate(target_len);
            }
        }
    }

    pub(super) fn retained_bytes(&self) -> u64 {
        let mut bytes = self.elements_heap;
        bytes = bytes.saturating_add(vec_cap_bytes(&self.lists));
        for (_, list) in &self.lists {
            bytes = bytes.saturating_add(vec_cap_bytes(&list.values));
            bytes = bytes.saturating_add(vec_cap_bytes(&list.charges));
        }
        bytes
    }
}

pub(super) enum QppPhase {
    Entry(QppTrail),
    Armed(QppTrail),
    Body(QppTrail),
    WaitingChild,
}

impl<'a> Frame<'a> {
    pub(super) fn charge(&self) -> u64 {
        match self {
            Frame::Step { charge, .. } => *charge,
            Frame::Rel(level) => level.charge,
            Frame::Qpp(level) => level.charge,
        }
    }
}

/// Running meter tracking dynamic heap allocations retained by the walk machine.
#[derive(Default)]
pub(super) struct WalkMeter {
    frames_state_bytes: u64,
    neighbors_bytes: u64,
    qpp_bytes: u64,
}

impl WalkMeter {
    pub(super) fn add_frame_state(&mut self, bytes: u64) {
        self.frames_state_bytes = self.frames_state_bytes.saturating_add(bytes);
    }

    pub(super) fn sub_frame_state(&mut self, bytes: u64) {
        self.frames_state_bytes = self.frames_state_bytes.saturating_sub(bytes);
    }

    pub(super) fn replace_frame_state(&mut self, old: u64, new: u64) {
        self.frames_state_bytes = self
            .frames_state_bytes
            .saturating_sub(old)
            .saturating_add(new);
    }

    pub(super) fn add_neighbors(&mut self, bytes: u64) {
        self.neighbors_bytes = self.neighbors_bytes.saturating_add(bytes);
    }

    pub(super) fn sub_neighbors(&mut self, bytes: u64) {
        self.neighbors_bytes = self.neighbors_bytes.saturating_sub(bytes);
    }

    pub(super) fn replace_neighbors(&mut self, old: u64, new: u64) {
        self.neighbors_bytes = self.neighbors_bytes.saturating_sub(old).saturating_add(new);
    }

    pub(super) fn add_qpp(&mut self, bytes: u64) {
        self.qpp_bytes = self.qpp_bytes.saturating_add(bytes);
    }

    pub(super) fn sub_qpp(&mut self, bytes: u64) {
        self.qpp_bytes = self.qpp_bytes.saturating_sub(bytes);
    }

    pub(super) fn replace_qpp(&mut self, old: u64, new: u64) {
        self.qpp_bytes = self.qpp_bytes.saturating_sub(old).saturating_add(new);
    }

    pub(super) fn total_bytes(&self) -> u64 {
        self.frames_state_bytes
            .saturating_add(self.neighbors_bytes)
            .saturating_add(self.qpp_bytes)
    }

    pub(super) fn reset(&mut self) {
        self.frames_state_bytes = 0;
        self.neighbors_bytes = 0;
        self.qpp_bytes = 0;
    }
}

/// The GPM walk machine: the driver loop over the frame stack. Built once
/// per `match_gpm_path` walk and run once per start state — the frame
/// stack drains (or is cleared, on the rider's halt) per run, so a start
/// state's frames never mix with another's.
pub(super) struct WalkMachine<'a, 'sink> {
    gctx: &'a GpmCtx<'a>,
    /// The pattern's resolved tables — the fused element/filter slot
    /// view (built in [`GpmFilters`]'s one resolve walk) and the groups'
    /// body slot tables, borrowed as one value so the machine cannot be
    /// built from two unrelated patterns' halves.
    filters: &'a GpmFilters<'a>,
    frames: Vec<Frame<'a>>,
    /// The pattern's sink: every complete top-level state (the
    /// [`Seq::Top`] end) is delivered here, in enumeration order.
    sink: &'sink mut StateSink<'sink>,
    /// Per-start-state edge-visit budget shared with `pattern_walk::WALK_BUDGET`.
    /// Reset in [`WalkMachine::run`] so each start state gets the full budget
    /// while a cyclic explosion fails promptly with `WalkBudgetExceeded`.
    budget: crate::pattern_walk::TrailWalkBudget,
    charge: WorkspaceCharge,
    meter: WalkMeter,
}

impl<'a> WalkMachine<'a, '_> {
    /// The machine's one construction: the walk's context, the pattern's
    /// resolved tables (one borrowed `GpmFilters`), and the pattern's
    /// sink.
    pub(super) fn new<'sink>(
        gctx: &'a GpmCtx<'a>,
        filters: &'a GpmFilters<'a>,
        sink: &'sink mut StateSink<'sink>,
    ) -> WalkMachine<'a, 'sink> {
        WalkMachine {
            gctx,
            filters,
            frames: Vec::new(),
            sink,
            budget: crate::pattern_walk::TrailWalkBudget::default(),
            charge: WorkspaceCharge::empty(),
            meter: WalkMeter::default(),
        }
    }

    fn sync_charge(&mut self) -> Result<()> {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.meter.frames_state_bytes,
            scan_frames_state_bytes(&self.frames),
            "incremental frames_state_bytes drifted from full scan"
        );
        let frames = &self.frames;
        let meter = &self.meter;
        self.charge
            .resize_with(|| meter_retained_bytes(frames, meter))
    }

    /// Run one start state's whole walk: the element walk from `index`
    /// over `state`, driving the frame stack to exhaustion (or the
    /// rider's halt — a global fact the driver reads between frames). The
    /// stack is empty when the call returns, either way: a drain finished
    /// every frame, and the halt exit clears the rest — a halted run's
    /// dead frames never leak into the next start state's walk.
    pub(super) fn run(&mut self, index: usize, state: GpmState) -> Result<()> {
        self.budget.reset();
        let charge = gpm_state_bytes(&state);
        let frame = Frame::Step {
            seq: Seq::Top,
            index,
            state,
            charge,
        };
        self.meter.add_frame_state(charge);
        self.frames.push(frame);
        self.sync_charge()?;
        let walked = self.drive();
        self.frames.clear();
        self.meter.reset();
        let _ = self.charge.resize(0);
        walked
    }

    /// The driver: dispatch the top frame until the stack drains or the
    /// rider halts. Every halt is global (`GpmCtx::halted`), so a halt
    /// anywhere ends the whole walk — the recursive engine's unwind
    /// through every enclosing activation, spelled as one return; the
    /// phase the driver's peek already matched rides into the arm, so
    /// the arms never re-read the top frame to recover it.
    fn drive(&mut self) -> Result<()> {
        while !self.gctx.halted() {
            let Some(frame) = self.frames.last() else {
                return Ok(());
            };
            // The driver's invariant: only the top frame runs.
            match frame {
                Frame::Step { .. } => self.step()?,
                Frame::Rel(_) => self.rel()?,
                Frame::Qpp(_) => {
                    qpp::qpp_entry(self.gctx, &mut self.frames, &mut self.meter)?;
                }
            }
            self.sync_charge()?;
        }
        Ok(())
    }

    /// The Step arm — the recursive `gpm_walk_elements` activation: the
    /// element at `index` against the frame's state. A node element
    /// accepts and advances in place; a relationship or quantified
    /// element pops this frame and pushes its expansion seeded with the
    /// state; the sequence's end is its terminal.
    fn step(&mut self) -> Result<()> {
        let (seq, index) = step_head(&self.frames);
        // `Seq` resolved once into the two facts it stands for: the
        // element table the position indexes, and the terminal the
        // sequence's end takes (the pattern's sink at the top level; the
        // body-end descent for a group body, by its owner's frame index).
        let (slots, terminal): (&[Slot<'a>], Option<usize>) = match seq {
            Seq::Top => (&self.filters.slots, None),
            Seq::Body { body, owner } => (&self.filters.bodies[body], Some(owner)),
        };
        let Some(slot) = slots.get(index) else {
            // The sequence's end: the terminal.
            let (_, _, state, charge) = pop_step(&mut self.frames);
            self.meter.sub_frame_state(charge);
            return match terminal {
                None => (*self.sink)(state),
                Some(owner) => {
                    qpp::qpp_descend(self.gctx, &mut self.frames, owner, state, &mut self.meter)
                }
            };
        };
        match slot {
            Slot::Node(node) => {
                // The four-stage node-accept pipeline (`gpm_accept_node`)
                // — a failed stage drops the state, before the following
                // elements enumerate for it.
                // The path completes at the top level's last element.
                let completion = self.gctx.completion_at(seq, index + 1);
                let (index, state, charge) = step_fields(&mut self.frames);
                let old_charge = *charge;
                if gpm_accept_node(self.gctx, node, state, completion)? {
                    *index += 1;
                    let new_charge = gpm_state_bytes(state);
                    if old_charge != new_charge {
                        self.meter.replace_frame_state(old_charge, new_charge);
                        *charge = new_charge;
                    }
                } else {
                    let frame = self.frames.pop().unwrap();
                    self.meter.sub_frame_state(frame.charge());
                }
                Ok(())
            }
            // The expansion's seed (the recursive `gpm_expand_relationship`'s
            // whole body): the hop bounds and the segment base, read before
            // the state moves into the level.
            Slot::Rel(rel, filter) => {
                let tail = expansion_tail(slots, index);
                let (seq, _, state, charge) = pop_step(&mut self.frames);
                self.meter.sub_frame_state(charge);
                let bounds =
                    crate::pattern_walk::hop_bounds_with(rel, || self.gctx.unbounded_dfs_cap());
                let base = state.rels.len();
                let frame = Frame::Rel(RelLevel::seeded(
                    seq, rel, filter, tail, bounds, base, state,
                ));
                self.meter.add_frame_state(frame.charge());
                self.frames.push(frame);
                Ok(())
            }
            Slot::Group(qpp, predicates, body) => {
                let tail = expansion_tail(slots, index);
                let (_, _, state, charge) = pop_step(&mut self.frames);
                self.meter.sub_frame_state(charge);
                let (qpp_bytes, frame_bytes) = qpp::qpp_seed(
                    self.gctx,
                    &mut self.frames,
                    qpp,
                    predicates,
                    *body,
                    tail,
                    state,
                )?;
                self.meter.add_qpp(qpp_bytes);
                self.meter.add_frame_state(frame_bytes);
                Ok(())
            }
        }
    }

    fn rel(&mut self) -> Result<()> {
        let Some(Frame::Rel(level)) = self.frames.pop() else {
            unreachable!("the rel arm runs with a rel level on top");
        };
        self.meter.sub_frame_state(level.charge);
        let exp = level.exp;
        let hops = level.hops;
        let opened_by = level.opened_by;
        let rebuild = |phase: RelPhase<'a>, opened_by| {
            let charge = phase.state().map_or(0, gpm_state_bytes);
            RelLevel {
                exp,
                hops,
                phase,
                opened_by,
                charge,
            }
        };
        match level.phase {
            RelPhase::Entry(state) => {
                let continuation = if hops < exp.bounds.0
                    || target_rejects_before_clone(self.gctx, &state, exp.target)?
                {
                    None
                } else {
                    let GpmCtx { graph, params, .. } = *self.gctx;
                    let mut accepted = state.clone();
                    let bound =
                        gpm_bind_rel(graph, &mut accepted.row, exp.rel, &state.rels[exp.base..]);
                    if bound
                        && self.gctx.walk.early.holds_at(
                            graph,
                            &accepted.row,
                            exp.rel.variable.as_ref(),
                            params,
                        )?
                        && gpm_accept_target(
                            self.gctx,
                            &mut accepted,
                            exp.target,
                            exp.stop_completion(self.gctx),
                        )?
                    {
                        Some((exp.seq, exp.continue_at, accepted))
                    } else {
                        None
                    }
                };
                let armed_frame = Frame::Rel(rebuild(RelPhase::Armed(state), opened_by));
                self.meter.add_frame_state(armed_frame.charge());
                self.frames.push(armed_frame);
                if let Some((seq, index, state)) = continuation {
                    let charge = gpm_state_bytes(&state);
                    let step_frame = Frame::Step {
                        seq,
                        index,
                        state,
                        charge,
                    };
                    self.meter.add_frame_state(charge);
                    self.frames.push(step_frame);
                }
                Ok(())
            }
            RelPhase::Armed(state) => {
                if hops >= exp.bounds.1 {
                    rel_finish_level(&mut self.frames, &mut self.meter, opened_by, state);
                    return Ok(());
                }
                let cursor = self.gctx.graph.hop_cursor(
                    state.current,
                    exp.rel.direction,
                    &exp.filter.types,
                )?;
                self.meter.add_neighbors(cursor.retained_bytes());
                let loop_frame = Frame::Rel(rebuild(RelPhase::Loop { state, cursor }, opened_by));
                self.meter.add_frame_state(loop_frame.charge());
                self.frames.push(loop_frame);
                Ok(())
            }
            RelPhase::Loop {
                mut state,
                mut cursor,
            } => {
                let old_bytes = cursor.retained_bytes();
                let hop = cursor.next_hop(self.gctx.graph)?;
                let new_bytes = cursor.retained_bytes();
                if old_bytes != new_bytes {
                    self.meter.replace_neighbors(old_bytes, new_bytes);
                }
                let Some(PeerHop { peer, rid }) = hop else {
                    self.meter.sub_neighbors(cursor.retained_bytes());
                    rel_finish_level(&mut self.frames, &mut self.meter, opened_by, state);
                    return Ok(());
                };
                let completion = exp.admission_completion(self.gctx);
                self.gctx.graph.cancel_tick()?;
                self.budget.charge()?;
                let admitted = !(self.gctx.walk.enforce_unique && state.used.contains(&rid))
                    && rel_admission_ok(
                        self.gctx, &mut state, exp.rel, exp.filter, completion, rid,
                    )?;
                if !admitted {
                    let loop_frame =
                        Frame::Rel(rebuild(RelPhase::Loop { state, cursor }, opened_by));
                    self.meter.add_frame_state(loop_frame.charge());
                    self.frames.push(loop_frame);
                    return Ok(());
                }
                self.gctx.walk.tallies.walk();
                let hop = state.push_hop(self.gctx.graph, rid, peer);
                let child = RelLevel::descended(exp, hops + 1, Some(hop), state);
                let waiting_frame =
                    Frame::Rel(rebuild(RelPhase::WaitingChild { cursor }, opened_by));
                self.meter.add_frame_state(waiting_frame.charge());
                self.frames.push(waiting_frame);
                let child_frame = Frame::Rel(child);
                self.meter.add_frame_state(child_frame.charge());
                self.frames.push(child_frame);
                Ok(())
            }
            RelPhase::WaitingChild { .. } => {
                unreachable!("a WaitingChild rel level never runs while its child holds the state")
            }
        }
    }
}

/// The expansion's target: the node element that follows the expansion
/// at `index`, when one does — the walk then advances past the pair; an
/// expansion with no node element behind it advances one element and
/// hands the expansion no target. The one spelling of the lookahead both
/// expansion arms read.
fn expansion_tail<'a>(slots: &[Slot<'a>], index: usize) -> (Option<&'a NodePattern>, usize) {
    match slots.get(index + 1) {
        Some(Slot::Node(node)) => (Some(node), index + 2),
        _ => (None, index + 1),
    }
}

/// The step frame's head, copied — the step arm's one guard on the
/// driver's dispatch invariant (the driver runs the step arm only on a
/// step frame), for the arm's read-only uses.
fn step_head(frames: &[Frame<'_>]) -> (Seq, usize) {
    match frames.last() {
        Some(Frame::Step { seq, index, .. }) => (*seq, *index),
        _ => unreachable!("the step arm runs with a step frame on top"),
    }
}

/// The step frame's mutable fields — the same invariant as
/// [`step_head`], for the node arm's in-place advance.
fn step_fields<'f>(frames: &'f mut [Frame<'_>]) -> (&'f mut usize, &'f mut GpmState, &'f mut u64) {
    match frames.last_mut() {
        Some(Frame::Step {
            index,
            state,
            charge,
            ..
        }) => (index, state, charge),
        _ => unreachable!("the step arm runs with a step frame on top"),
    }
}

/// The step frame's pop, whole — the same invariant again, for the arm's
/// three consume sites (the terminal and both expansion seeds).
fn pop_step(frames: &mut Vec<Frame<'_>>) -> (Seq, usize, GpmState, u64) {
    match frames.pop() {
        Some(Frame::Step {
            seq,
            index,
            state,
            charge,
        }) => (seq, index, state, charge),
        _ => unreachable!("the step arm pops the step frame it dispatched on"),
    }
}

fn rel_finish_level<'a>(
    frames: &mut Vec<Frame<'a>>,
    meter: &mut WalkMeter,
    opened_by: Option<HopFrame>,
    mut state: GpmState,
) {
    let Some(hop) = opened_by else {
        return;
    };
    hop.pop(&mut state);
    match frames.pop() {
        Some(Frame::Rel(parent)) => {
            let RelPhase::WaitingChild { cursor } = parent.phase else {
                unreachable!("a hop-opened rel level finishes on a WaitingChild parent");
            };
            let charge = gpm_state_bytes(&state);
            let parent_frame = Frame::Rel(RelLevel {
                phase: RelPhase::Loop { state, cursor },
                charge,
                ..parent
            });
            meter.add_frame_state(charge);
            frames.push(parent_frame);
        }
        _ => unreachable!("a hop-opened rel level finishes on a WaitingChild parent"),
    }
}

/// The per-neighbor rel admission pipeline — the type-expression label
/// match and the property-map comparison (the classic walker's own
/// spelling of the pair, `rel_edge_ok`: the type through the rel's stub,
/// the wanted property entries read key by key — never the full record,
/// LABS-853), then the inline `WHERE` (with the rel variable bound to
/// its stub for the predicate's read — property reads go through the
/// graph, `prop`'s graph-first policy) — the one spelling the walk's
/// per-neighbor loop reads; the classic walker reads the same
/// `rel_edge_ok` beside `static_rel_type_ok` (`hop_candidate`). Both
/// engines enumerate by the element's static `types` (interned ids,
/// LABS-801): the resolved `filter` is the walk's once-computed verdict,
/// and `rel_edge_ok` reads it through the `RelHop` carrier.
fn rel_admission_ok(
    gctx: &GpmCtx<'_>,
    state: &mut GpmState,
    rel: &RelPattern,
    filter: &RelFilter,
    completion: Completion,
    rid: RelId,
) -> Result<bool> {
    let GpmCtx { graph, params, .. } = *gctx;
    if !rel_edge_ok(
        graph,
        rid,
        RelHop {
            pattern: rel,
            filter,
        },
        &state.row,
        params,
    )? {
        return Ok(false);
    }
    // The rel's optional inline `WHERE`, the one per-edge spelling
    // (`rel_inline_where_ok`): the absent gate and the stub row live
    // there; this site's delta is the readiness fold, deferring an
    // unready predicate — or, before the path completes, a raising one —
    // to the completion check.
    let deferred = &mut state.deferred;
    crate::pattern_walk::rel_inline_where_ok(
        graph,
        &state.row,
        rel,
        rid,
        |predicate_row, predicate| {
            deferred.admit_inline_where(graph, predicate_row, Some(predicate), params, completion)
        },
    )
}

#[cfg(test)]
#[path = "walk_tests.rs"]
mod tests;
