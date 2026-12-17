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

use relate_ir::{NodePattern, QuantifiedPathPattern, RelPattern};

use crate::graph::PeerHop;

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

/// One hop level of a var-length relationship expansion — the recursive
/// `gpm_rel_dfs` activation's whole state. `state` is the walk state this
/// level owns, `None` exactly while the child level above holds it;
/// `opened_by` is the hop-undo record of the hop that opened this level
/// (`None` for the expansion's first level), applied when the level
/// finishes and the state returns to its parent.
pub(super) struct RelLevel<'a> {
    pub(super) seq: Seq,
    pub(super) rel: &'a RelPattern,
    pub(super) filter: &'a RelFilter,
    pub(super) target: Option<&'a NodePattern>,
    /// Where the walk continues in `seq` on an accepted stop — the
    /// element behind the rel, when one follows.
    pub(super) continue_at: usize,
    /// The resolved hop-bound pair (`pattern_walk::hop_bounds_with` with
    /// the GPM engine's unbounded ceiling, `GpmCtx::unbounded_dfs_cap`),
    /// computed once at the expansion's seed.
    pub(super) bounds: (u32, u32),
    pub(super) hops: u32,
    /// Where this expansion's rel segment begins in the walk state's
    /// `rels` — the stop binds `rels[base..]`.
    pub(super) base: usize,
    /// This level's candidate hops, collected once in the `Armed` phase
    /// (after the stop-offer, the recursive order); the loop walks it by
    /// `cursor`, degree-bounded.
    pub(super) neighbors: Vec<PeerHop>,
    pub(super) cursor: usize,
    pub(super) phase: RelPhase,
    pub(super) opened_by: Option<HopFrame>,
    pub(super) state: Option<GpmState>,
}

impl<'a> RelLevel<'a> {
    /// Where an accepted stop's target bind sits relative to the path's
    /// completion: at the stop's continuation.
    fn stop_completion(&self, gctx: &GpmCtx<'_>) -> Completion {
        gctx.completion_at(self.seq, self.continue_at)
    }

    /// Where a hop's per-hop admission sits relative to the path's
    /// completion: a single-hop relationship's predicate defers while its
    /// target, or an element behind it, still binds (the finished row
    /// re-checks it, `GpmState::deferred`) — the target binds after the
    /// admission, so its own position is the continuation when one
    /// follows ([`expansion_tail`] advanced past it). A var-length one
    /// decides at every hop: the finished row binds its list, not the
    /// one hop.
    fn admission_completion(&self, gctx: &GpmCtx<'_>) -> Completion {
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

    /// One level descended from `parent`'s: the expansion-invariant half
    /// (`seq`, `rel`, `filter`, `target`, `continue_at`, `bounds`,
    /// `base`) carried whole from the parent, the level's own hop count,
    /// undo record and state the caller's. The mirror of
    /// [`QppLevel::descended`] — both construction sites (the element
    /// walk's seed and the loop's child push) call it, so the
    /// expansion-invariant fields are spelled once.
    pub(super) fn descended(
        parent: &Self,
        hops: u32,
        opened_by: Option<HopFrame>,
        state: GpmState,
    ) -> Self {
        RelLevel {
            seq: parent.seq,
            rel: parent.rel,
            filter: parent.filter,
            target: parent.target,
            continue_at: parent.continue_at,
            bounds: parent.bounds,
            hops,
            base: parent.base,
            neighbors: Vec::new(),
            cursor: 0,
            phase: RelPhase::Entry,
            opened_by,
            state: Some(state),
        }
    }

    /// The expansion's first level, seeded by the element walk with the
    /// state it popped — [`Self::descended`] with no parent to carry. The
    /// stop's continuation arrives as the [`expansion_tail`] pair it was
    /// computed as (the target and the position behind it are one fact).
    pub(super) fn seeded(
        seq: Seq,
        rel: &'a RelPattern,
        filter: &'a RelFilter,
        tail: (Option<&'a NodePattern>, usize),
        bounds: (u32, u32),
        base: usize,
        state: GpmState,
    ) -> Self {
        RelLevel {
            seq,
            rel,
            filter,
            target: tail.0,
            continue_at: tail.1,
            bounds,
            hops: 0,
            base,
            neighbors: Vec::new(),
            cursor: 0,
            phase: RelPhase::Entry,
            opened_by: None,
            state: Some(state),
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
    /// This level's accumulators, each carrying its vocabulary name — a
    /// stop binds them as the group lists, a descent clones and extends
    /// them into the child level. The name rides with the list, so no
    /// consumer re-aligns two parallel vectors.
    pub(super) lists: Vec<(Arc<str>, Arc<Vec<Value>>)>,
    pub(super) reduces: Vec<qpp::BranchReduce<'a>>,
    pub(super) marks: (usize, usize),
    pub(super) phase: QppPhase,
    pub(super) trail: Option<GpmState>,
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
        lists: Vec<(Arc<str>, Arc<Vec<Value>>)>,
        reduces: Vec<qpp::BranchReduce<'a>>,
        trail: GpmState,
    ) -> Self {
        QppLevel {
            parent: Some(owner),
            expansion: parent.expansion.clone(),
            count: parent.count + 1,
            lists,
            reduces,
            marks: (trail.nodes.len(), trail.rels.len()),
            phase: QppPhase::Entry,
            trail: Some(trail),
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
    },
    /// One [`RelLevel`] hop level — the rel arm's frame.
    Rel(RelLevel<'a>),
    /// One [`QppLevel`] repetition level — the quantified arm's frame.
    Qpp(QppLevel<'a>),
}

/// One rel level's progress through its activation (the recursive
/// function's entry-to-loop ordering, spelled as phases so a pushed
/// continuation suspends the level exactly where the recursion's
/// `deliver` call did).
#[derive(Clone, Copy)]
pub(super) enum RelPhase {
    /// The stop-offer has not run yet.
    Entry,
    /// The stop-offer ran (its continuation may sit above); the max gate
    /// and the neighbor collection are pending.
    Armed,
    /// The candidate loop is live.
    Loop,
}

/// One repetition level's progress through its activation — the
/// [`RelPhase`] shape over the quantified arm's entry (stop-offer, then
/// max gate and body build, then the body walk above).
#[derive(Clone, Copy)]
pub(super) enum QppPhase {
    /// The stop-offer has not run yet.
    Entry,
    /// The stop-offer ran; the max gate and the body build are pending.
    Armed,
    /// The body walk is (or was) running above this level.
    Body,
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
        }
    }

    /// Run one start state's whole walk: the element walk from `index`
    /// over `state`, driving the frame stack to exhaustion (or the
    /// rider's halt — a global fact the driver reads between frames). The
    /// stack is empty when the call returns, either way: a drain finished
    /// every frame, and the halt exit clears the rest — a halted run's
    /// dead frames never leak into the next start state's walk.
    pub(super) fn run(&mut self, index: usize, state: GpmState) -> Result<()> {
        self.budget.reset();
        self.frames.push(Frame::Step {
            seq: Seq::Top,
            index,
            state,
        });
        let walked = self.drive();
        self.frames.clear();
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
                Frame::Rel(level) => {
                    let phase = level.phase;
                    self.rel(phase)?
                }
                Frame::Qpp(level) => {
                    let phase = level.phase;
                    qpp::qpp_entry(self.gctx, &mut self.frames, phase)?
                }
            }
        }
        Ok(())
    }

    /// The Step arm — the recursive `gpm_walk_elements` activation: the
    /// element at `index` against the frame's state. A node element
    /// accepts and advances in place; a relationship or quantified
    /// element pops this frame and pushes its expansion seeded with the
    /// state; the sequence's end is its terminal.
    fn step(&mut self) -> Result<()> {
        let WalkMachine {
            gctx,
            filters,
            frames,
            sink,
            ..
        } = self;
        let gctx = *gctx;
        let (seq, index) = step_head(frames);
        // `Seq` resolved once into the two facts it stands for: the
        // element table the position indexes, and the terminal the
        // sequence's end takes (the pattern's sink at the top level; the
        // body-end descent for a group body, by its owner's frame index).
        let (slots, terminal): (&[Slot<'a>], Option<usize>) = match seq {
            Seq::Top => (&filters.slots, None),
            Seq::Body { body, owner } => (&filters.bodies[body], Some(owner)),
        };
        let Some(slot) = slots.get(index) else {
            // The sequence's end: the terminal.
            let (_, _, state) = pop_step(frames);
            return match terminal {
                None => (*sink)(state),
                Some(owner) => qpp::qpp_descend(gctx, frames, owner, state),
            };
        };
        match slot {
            Slot::Node(node) => {
                // The four-stage node-accept pipeline (`gpm_accept_node`)
                // — a failed stage drops the state, before the following
                // elements enumerate for it.
                // The path completes at the top level's last element.
                let completion = gctx.completion_at(seq, index + 1);
                let (index, state) = step_fields(frames);
                if gpm_accept_node(gctx, node, state, completion)? {
                    *index += 1;
                } else {
                    frames.pop();
                }
                Ok(())
            }
            // The expansion's seed (the recursive `gpm_expand_relationship`'s
            // whole body): the hop bounds and the segment base, read before
            // the state moves into the level.
            Slot::Rel(rel, filter) => {
                let tail = expansion_tail(slots, index);
                let (seq, _, state) = pop_step(frames);
                let bounds = crate::pattern_walk::hop_bounds_with(rel, || gctx.unbounded_dfs_cap());
                let base = state.rels.len();
                frames.push(Frame::Rel(RelLevel::seeded(
                    seq, rel, filter, tail, bounds, base, state,
                )));
                Ok(())
            }
            Slot::Group(qpp, predicates, body) => {
                let tail = expansion_tail(slots, index);
                let (_, _, state) = pop_step(frames);
                qpp::qpp_seed(gctx, frames, qpp, predicates, *body, tail, state)
            }
        }
    }

    /// The Rel arm — the recursive `gpm_rel_dfs` activation: the
    /// stop-offer at entry, the max gate, then the candidate loop; each
    /// admitted candidate's hop pushes the next level with the walk state
    /// moved into it. One candidate per dispatch — the loop holds no sink
    /// call, so nothing can suspend it mid-candidate.
    fn rel(&mut self, phase: RelPhase) -> Result<()> {
        let WalkMachine {
            gctx,
            frames,
            budget,
            ..
        } = self;
        let gctx = *gctx;
        let GpmCtx { graph, params, .. } = *gctx;
        match phase {
            RelPhase::Entry => {
                // The stop-offer: the state's rel segment binds (or
                // reconciles), the early conjuncts whose reading completed
                // at this rel run, then the target accept — an accepted
                // stop delivers its clone to the continuation, exactly
                // where the recursion's `deliver` call ran it.
                let continuation = {
                    let level = rel_level(frames);
                    level.phase = RelPhase::Armed;
                    let state = level
                        .state
                        .as_mut()
                        .expect("the level holds its state at entry");
                    if level.hops < level.bounds.0 {
                        return Ok(());
                    }
                    // The shared clone-free early reject the stops take
                    // before copying the state (`target_rejects_before_clone`):
                    // its label-only verdict is the post-clone accept's.
                    if target_rejects_before_clone(gctx, state, level.target)? {
                        return Ok(());
                    }
                    let mut accepted = state.clone();
                    let bound = gpm_bind_rel(
                        graph,
                        &mut accepted.row,
                        level.rel,
                        &state.rels[level.base..],
                    );
                    if bound
                        && gctx.walk.early.holds_at(
                            graph,
                            &accepted.row,
                            level.rel.variable.as_ref(),
                            params,
                        )?
                        && gpm_accept_target(
                            gctx,
                            &mut accepted,
                            level.target,
                            level.stop_completion(gctx),
                        )?
                    {
                        Some((level.seq, level.continue_at, accepted))
                    } else {
                        None
                    }
                };
                if let Some((seq, index, state)) = continuation {
                    frames.push(Frame::Step { seq, index, state });
                }
                Ok(())
            }
            RelPhase::Armed => {
                // The max gate, then the neighbor collection — the
                // recursion's order: the stop-offer first, the enumeration
                // after. This level's candidate hops, collected once into
                // the frame's own degree-bounded list — the same fused hop
                // walk the recursion enumerated per candidate (the base
                // walk copies hop ids out of its guard before callbacks,
                // so collecting adds no re-entrancy).
                let over_max = {
                    let level = rel_level(frames);
                    level.hops >= level.bounds.1
                };
                if over_max {
                    rel_finish(frames);
                    return Ok(());
                }
                rel_level(frames).phase = RelPhase::Loop;
                let mut collected = Vec::new();
                {
                    let level = rel_level(frames);
                    let current = level.state.as_ref().expect("armed holds the state").current;
                    graph.try_for_each_hop_resolved(
                        current,
                        level.rel.direction,
                        &level.filter.types,
                        |rid, peer| {
                            // The cancellation window, per resolved hop —
                            // the deleted DFS's own cadence, kept so a
                            // statement cancel interrupts the scan of a
                            // high-degree node instead of running past it
                            // to the first Loop-phase tick.
                            graph.cancel_tick()?;
                            collected.push(PeerHop { peer, rid });
                            Ok::<(), relate_core::Error>(())
                        },
                    )?;
                    level.neighbors = collected;
                }
                Ok(())
            }
            RelPhase::Loop => {
                let candidate = {
                    let level = rel_level(frames);
                    level.neighbors.get(level.cursor).copied()
                };
                let Some(PeerHop { peer, rid }) = candidate else {
                    // The candidates are exhausted: the level is done.
                    rel_finish(frames);
                    return Ok(());
                };
                // The candidate's ordered checks, the recursion's own
                // order: the cancellation tick, the uniqueness gate, the
                // admission, the walk tally, then the hop. A rejected
                // candidate advances the cursor and re-dispatches.
                let child = {
                    let level = rel_level(frames);
                    let completion = level.admission_completion(gctx);
                    let state = level
                        .state
                        .as_mut()
                        .expect("the loop holds the state between candidates");
                    graph.cancel_tick()?;
                    budget.charge()?;
                    // One admission verdict — a candidate that may not be
                    // taken (already consumed under the uniqueness gate,
                    // or refused by the admission pipeline) — one
                    // advance-and-return tail.
                    let admitted = !(gctx.walk.enforce_unique && state.used.contains(&rid))
                        && rel_admission_ok(gctx, state, level.rel, level.filter, completion, rid)?;
                    if !admitted {
                        level.cursor += 1;
                        return Ok(());
                    }
                    gctx.walk.tallies.walk();
                    // Descend in place: the hop's mutations go onto the
                    // state and come off again when the child level
                    // returns (the parent module's HopFrame pairing).
                    let hop = state.push_hop(graph, rid, peer);
                    let state = level.state.take().expect("the loop held the state");
                    RelLevel::descended(level, level.hops + 1, Some(hop), state)
                };
                frames.push(Frame::Rel(child));
                Ok(())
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
fn step_fields<'f>(frames: &'f mut [Frame<'_>]) -> (&'f mut usize, &'f mut GpmState) {
    match frames.last_mut() {
        Some(Frame::Step { index, state, .. }) => (index, state),
        _ => unreachable!("the step arm runs with a step frame on top"),
    }
}

/// The step frame's pop, whole — the same invariant again, for the arm's
/// three consume sites (the terminal and both expansion seeds).
fn pop_step(frames: &mut Vec<Frame<'_>>) -> (Seq, usize, GpmState) {
    match frames.pop() {
        Some(Frame::Step { seq, index, state }) => (seq, index, state),
        _ => unreachable!("the step arm pops the step frame it dispatched on"),
    }
}

/// The machine's rel-level accessor: the driver dispatches the rel arm
/// only on a rel level, so this is the arm's one guard on that invariant.
pub(super) fn rel_level<'f, 'a>(frames: &'f mut [Frame<'a>]) -> &'f mut RelLevel<'a> {
    match frames.last_mut() {
        Some(Frame::Rel(level)) => level,
        _ => unreachable!("the rel arm runs with a rel level on top"),
    }
}

/// One rel level's finish: a level a parent level's loop opened (the
/// `opened_by` hop record) unwinds that hop and hands the walk state
/// back, the parent's candidate cursor moving past the returned one.
/// A step-seeded level — an element position, or an accepted stop's
/// continuation, which owns its own state exactly as the recursion's
/// nested call did — drops the state with the expansion: the frame
/// below it is some other expansion's suspended machinery, never its
/// parent.
pub(super) fn rel_finish(frames: &mut Vec<Frame<'_>>) {
    let level = match frames.pop() {
        Some(Frame::Rel(level)) => level,
        _ => unreachable!("rel_finish runs with a rel level on top"),
    };
    let mut state = level.state.expect("a finishing level holds its state");
    let Some(hop) = level.opened_by else {
        // Step-seeded: the state dies with the expansion.
        return;
    };
    hop.pop(&mut state);
    match frames.last_mut() {
        Some(Frame::Rel(parent)) => {
            parent.state = Some(state);
            parent.cursor += 1;
        }
        // The driver's invariant: a hop-opened level sits directly on the
        // parent level whose loop pushed it.
        _ => unreachable!("a hop-opened rel level finishes on its parent"),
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
