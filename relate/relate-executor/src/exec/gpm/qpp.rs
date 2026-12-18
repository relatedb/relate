//! Quantified path patterns (the machine's quantified arm, ADR-0758): the
//! expansion's preparation (`qpp_seed`), one repetition level's dispatch
//! (`qpp_entry`: the stop-offer, the max gate, the body build), the
//! body-end descent (`qpp_descend` — one complete body iteration becomes
//! the child level's trail), and the level finish (`qpp_finish` — the
//! trail returns to the parent level, truncated to its marks). Beside
//! them the reduce machinery: the per-variable group accumulators (riding
//! the machine's [`QppLevel`] frames), and the mid-path `allReduce`
//! inliner (an allReduce conjunct of the MATCH WHERE whose list is one of
//! the quantification's group lists is evaluated per iteration, pruning
//! the branch the moment a prefix predicate is false — a null prefix
//! poisons the fold instead, since the list evaluator scans past a null
//! and a later element can raise).

use std::sync::Arc;

use super::walk::{Frame, QppExpansion, QppLevel, QppPhase, Seq};
use super::*;
use relate_ir::{PatternElement, QuantifiedPathPattern};

/// One inlined allReduce's running state down a DFS branch: the fold, or
/// `None` once a step (or the initial) raised — the branch then runs
/// unpruned and the post-filter, which stays in place, reproduces the
/// error on whatever rows survive. Pruning never changes which errors
/// surface: a raised step would raise identically in the post-filter of
/// every row this branch produces, and a branch that produces no rows was
/// never evaluated there.
#[derive(Clone)]
pub(super) struct BranchReduce<'a> {
    spec: &'a InlinedAllReduce<'a>,
    fold: Option<AllReduceFold<'a>>,
}

/// The inlined allReduce specs tracking this quantification (their group
/// is one of its accumulated names), each with its fold started from the
/// initial's value on the entering row. A spec whose initial raises is
/// poisoned from the start (`fold: None`).
///
/// The `gctx` parameter ties to the frame's own lifetime (`&'a
/// GpmCtx<'a>`): the returned reduces borrow the walk state's inlined
/// specs at that lifetime, the borrow the child levels' frames carry —
/// the sibling entry functions take `&GpmCtx<'_>` because they read the
/// context without storing a borrow of it.
fn active_reduces<'a>(gctx: &'a GpmCtx<'a>, names: &[String], row: &Row) -> Vec<BranchReduce<'a>> {
    let GpmCtx { graph, params, .. } = *gctx;
    let inlined = &gctx.walk.inlined;
    #[cfg(test)]
    if allreduce_pruning_disabled() {
        return Vec::new();
    }
    inlined
        .iter()
        .filter(|spec| names.iter().any(|name| name.as_str() == spec.group))
        .map(|spec| {
            let fold = match eval(graph, row, spec.initial, params) {
                // A raising initial poisons the fold rather than
                // propagating: the untouched post-filter raises it on the
                // rows that survive, exactly as it did before inlining.
                Ok(acc) => Some(AllReduceFold::start(
                    acc,
                    spec.accumulator,
                    spec.ident,
                    spec.expression,
                )),
                Err(_) => None,
            };
            BranchReduce { spec, fold }
        })
        .collect()
}

/// Advance every inlined fold one iteration down this branch. `false`
/// means a predicate is false on the new prefix and no extension of the
/// branch can make the allReduce conjunct true — `eval_all_reduce`
/// returns false the moment a prefix predicate is false — so the caller
/// drops the iteration. A null prefix verdict is NOT deciding: the list
/// evaluator scans past a null (`saw_null`, the scan continues) and a
/// later element can still raise, erroring the row — pruning on null
/// could swallow that error, so a null verdict poisons the fold and the
/// branch runs unpruned, the post-filter deciding on the completed row
/// (review round 1, the null-prefix-then-raise reproducer). A raising
/// step poisons that fold the same way and the scan continues.
fn advance_reduces(
    gctx: &GpmCtx<'_>,
    reduces: &mut [BranchReduce<'_>],
    iteration_row: &Row,
) -> Result<bool> {
    let GpmCtx { graph, params, .. } = *gctx;
    for reduce in reduces.iter_mut() {
        let Some(mut fold) = reduce.fold.take() else {
            continue; // poisoned: this branch runs unpruned
        };
        let Some(element) = iteration_row.get_name(reduce.spec.group).cloned() else {
            // No element appended this iteration: nothing to fold and
            // nothing to check, matching the group accumulation's skip.
            reduce.fold = Some(fold);
            continue;
        };
        let verdict = fold.step(
            graph,
            &mut iteration_row.clone(),
            &element,
            reduce.spec.predicate,
            params,
        );
        match verdict {
            Ok(AllReduceStep::Holds) => reduce.fold = Some(fold),
            // False is deciding: no extension survives the post-filter.
            Ok(AllReduceStep::Failed) => return Ok(false),
            // Null is not: poison the fold, never prune on it.
            Ok(AllReduceStep::Null) => reduce.fold = None,
            Err(_) => reduce.fold = None,
        }
    }
    Ok(true)
}

#[cfg(test)]
thread_local! {
    /// Test hook: stand the mid-path allReduce pruning down (the
    /// post-filter still applies), so a differential test can run the
    /// very same statement both ways.
    static ALLREDUCE_PRUNING_DISABLED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Run `f` with the mid-path allReduce pruning stood down. The flag is
/// restored on unwind too, so a panicking assertion inside the closure
/// cannot leave the pruning disabled for every later test on the thread.
#[cfg(test)]
pub(super) fn with_allreduce_pruning_disabled<R>(f: impl FnOnce() -> R) -> R {
    super::super::test_support::with_flag_disabled(&ALLREDUCE_PRUNING_DISABLED, f)
}

#[cfg(test)]
fn allreduce_pruning_disabled() -> bool {
    ALLREDUCE_PRUNING_DISABLED.with(|flag| flag.get())
}

/// Seed one quantified expansion's first repetition level — the recursive
/// `gpm_expand_quantified`'s preparation, whole: the group's rebinding
/// vocabulary (`gpm_group_vocabulary`), the non-local singleton names its
/// predicates reference bound to null on the trail row (ADR-0335), the
/// pre-bound group lists captured once (the legacy exact-trail pins,
/// LABS-661), the inlined reduces started, and the repetition ceiling
/// resolved (the group's written max, or the GPM engine's unbounded
/// ceiling — `GpmCtx::unbounded_dfs_cap`, the walk-memoized rel-table
/// bound that makes an unbounded walk sound under DIFFERENT
/// RELATIONSHIPS on a cyclic graph, ADR-0471 §3).
pub(super) fn qpp_seed<'a>(
    gctx: &'a GpmCtx<'a>,
    frames: &mut Vec<Frame<'a>>,
    qpp: &'a QuantifiedPathPattern,
    predicates: &Arc<super::GroupPredicates>,
    body: usize,
    tail: (Option<&'a NodePattern>, usize),
    trail: GpmState,
) -> Result<()> {
    // The group's whole rebinding vocabulary — inner element names plus
    // the subpath variable — from the one spelling every consumer reads.
    // (A predicate reading a later-declared singleton is no longer
    // pre-bound to null here: ADR-0754 defers it to the completion, once
    // per iteration, against the later name's final binding.)
    let mut names = Vec::new();
    gpm_group_vocabulary(qpp, &mut names);
    // The pre-bound group lists (the legacy var-length reuse rule,
    // LABS-661): a group name the entering row already binds to a list
    // pins the exact trail — the accumulated list must equal that binding
    // for a branch to be accepted (`WITH [r1, r2] AS rs MATCH
    // (a)-[rs*]->(b)`), the same compatibility check `gpm_bind_rel`
    // applies to a relationship variable. A fresh name (absent or null —
    // `prebound`, the pinned-or-fresh policy every rebinding reads) pins
    // nothing.
    let prebound: BTreeMap<String, Value> = names
        .iter()
        .filter_map(|name| match prebound(trail.row.get(name)) {
            Prebound::Fresh => None,
            Prebound::Pinned(pinned) => Some((name.clone(), pinned.clone())),
        })
        .collect();
    let lists = names
        .iter()
        .map(|name| (Arc::from(name.as_str()), Arc::new(Vec::new())))
        .collect();
    let reduces = active_reduces(gctx, &names, &trail.row);
    let marks = (trail.nodes.len(), trail.rels.len());
    frames.push(Frame::Qpp(QppLevel {
        parent: None,
        expansion: QppExpansion {
            qpp,
            body,
            target: tail.0,
            continue_at: tail.1,
            max: qpp.max.unwrap_or_else(|| gctx.unbounded_dfs_cap()),
            prebound: Arc::new(prebound),
            predicates: Arc::clone(predicates),
        },
        count: 0,
        lists,
        reduces,
        marks,
        phase: QppPhase::Entry(trail),
    }));
    Ok(())
}

pub(super) fn qpp_entry(gctx: &GpmCtx<'_>, frames: &mut Vec<Frame<'_>>) -> Result<()> {
    let GpmCtx { graph, params, .. } = *gctx;
    let Some(Frame::Qpp(QppLevel {
        parent,
        expansion,
        count,
        lists,
        reduces,
        marks,
        phase,
    })) = frames.pop()
    else {
        unreachable!("the quantified arm runs with a repetition level on top");
    };
    let owner = frames.len();
    match phase {
        QppPhase::Entry(trail) => {
            let continuation = if count < expansion.qpp.min
                || target_rejects_before_clone(gctx, &trail, expansion.target)?
                || !lists
                    .iter()
                    .all(|(name, values)| prebound_pins(expansion.prebound.get(&**name), values))
            {
                None
            } else {
                let mut accepted = trail.clone();
                if expansion.predicates.defers() {
                    accepted
                        .deferred
                        .push_qpp(DeferredQpp::new(&expansion.predicates, count));
                }
                for (name, values) in lists.iter() {
                    accepted
                        .row
                        .insert((*name).to_string(), Value::List(Arc::clone(values)));
                }
                let completion = gctx.completion_at(Seq::Top, expansion.continue_at);
                if gpm_accept_target(gctx, &mut accepted, expansion.target, completion)? {
                    Some((expansion.continue_at, accepted))
                } else {
                    None
                }
            };
            frames.push(Frame::Qpp(QppLevel {
                parent,
                expansion,
                count,
                lists,
                reduces,
                marks,
                phase: QppPhase::Armed(trail),
            }));
            if let Some((index, state)) = continuation {
                frames.push(Frame::Step {
                    seq: Seq::Top,
                    index,
                    state,
                });
            }
            Ok(())
        }
        QppPhase::Armed(mut trail) => {
            if count >= expansion.max {
                qpp_finish_level(frames, parent, trail);
                return Ok(());
            }
            // Flat label-alternation lowerings do not open on a Node element and have no iteration walk.
            let Some(PatternElement::Node(first)) = expansion.qpp.elements.first() else {
                qpp_finish_level(frames, parent, trail);
                return Ok(());
            };
            let mut clean = std::mem::take(&mut trail.row);
            for (name, _) in lists.iter() {
                clean.shift_remove(name);
            }
            let current = trail.current;
            if !gpm_bind_boundary_node(graph, params, first, current, &mut clean)? {
                qpp_finish_level(frames, parent, trail);
                return Ok(());
            }
            let mut local_start = Vec::new();
            push_visible_node(graph, current, &mut local_start);
            let iter_start = GpmState {
                row: clean,
                used: std::mem::take(&mut trail.used),
                current,
                nodes: local_start,
                rels: Vec::new(),
                deferred: DeferredPredicates::default(),
            };
            let seq = Seq::Body {
                body: expansion.body,
                owner,
            };
            frames.push(Frame::Qpp(QppLevel {
                parent,
                expansion,
                count,
                lists,
                reduces,
                marks,
                phase: QppPhase::Body(trail),
            }));
            frames.push(Frame::Step {
                seq,
                index: 1,
                state: iter_start,
            });
            Ok(())
        }
        QppPhase::Body(trail) => {
            qpp_finish_level(frames, parent, trail);
            Ok(())
        }
        QppPhase::WaitingChild => {
            unreachable!("a WaitingChild qpp level never runs while its child holds the trail")
        }
    }
}

/// Whether one pre-bound pin holds for this stop's accumulated list — the
/// legacy exact-trail compatibility half of the stop's gate, spelled once
/// so the stop-offer's check is a quantified fold over the pins.
fn prebound_pins(pinned: Option<&Value>, values: &Arc<Vec<Value>>) -> bool {
    pinned.is_none_or(|pinned| pinned.eq_non_null(&Value::List(Arc::clone(values))))
}

/// The body-end descent — the recursive `gpm_qpp_dfs`'s `descend`
/// closure, run at the body sequence's terminal: one complete iteration
/// becomes the child repetition level's trail (its row, used-set and
/// current replace the trail's; its chain ids extend the trail's slices),
/// with this level's accumulated groups advanced one iteration.
pub(super) fn qpp_descend(
    gctx: &GpmCtx<'_>,
    frames: &mut Vec<Frame<'_>>,
    owner: usize,
    iteration: GpmState,
) -> Result<()> {
    // The halt gate has one home — the driver's loop, which never
    // dispatches a frame once the rider halted — so this entry, like the
    // step arm's, relies on it.
    let GpmCtx { graph, params, .. } = *gctx;
    // The owner level, accessed once: the read phase (the predicates,
    // the reduce folds, the accumulators' extension) and the trail take
    // all run under this one borrow — the child is built owned inside it
    // and pushed after it ends.
    let child = {
        let Some(Frame::Qpp(level)) = frames.get_mut(owner) else {
            unreachable!("the body walk runs above its owner level")
        };
        // Quantifications never nest, so the iteration carries no
        // deferred claim of its own.
        debug_assert!(iteration.deferred.is_empty());
        // The group's eager predicates gate each hop (ADR-0754) — the
        // deferred ones ride the accepted states, not the iterations.
        if !level
            .expansion
            .predicates
            .eager_hold(graph, &iteration.row, params)?
        {
            return Ok(());
        }
        gctx.walk.tallies.hop();
        let mut next_reduces = level.reduces.clone();
        if !advance_reduces(gctx, &mut next_reduces, &iteration.row)? {
            return Ok(());
        }
        // Each accumulator takes this iteration's binding for its name —
        // the subpath variable's the constructed path, every other
        // name's the iteration row's binding. Every list carries its
        // name, so the extension reads it directly; every row binding
        // exists because the body walk binds each named element at its
        // accept and returns only complete iterations — an absent binding
        // is an invariant break, never a skip.
        let mut next_lists = level.lists.clone();
        for (name, values) in &mut next_lists {
            let list = Arc::make_mut(values);
            if level
                .expansion
                .qpp
                .subpath_variable
                .as_ref()
                .is_some_and(|v| v == name.as_ref())
            {
                // the subpath variable observes the iteration's path —
                // the one place an iteration's slices materialize
                list.push(Value::from_path(super::materialize_path(
                    graph,
                    &iteration.nodes,
                    &iteration.rels,
                )));
            } else {
                list.push(
                    iteration
                        .row
                        .get(name)
                        .expect("a complete iteration row binds every vocabulary name")
                        .clone(),
                );
            }
        }
        let QppPhase::Body(mut trail) = std::mem::replace(&mut level.phase, QppPhase::WaitingChild)
        else {
            unreachable!("the owner level holds its trail in Body while its body walks");
        };
        trail.row = iteration.row;
        trail.used = iteration.used;
        trail.current = iteration.current;
        trail.nodes.extend(iteration.nodes.into_iter().skip(1));
        trail.rels.extend(iteration.rels);
        QppLevel::descended(level, owner, next_lists, next_reduces, trail)
    };
    frames.push(Frame::Qpp(child));
    Ok(())
}

fn qpp_finish_level(frames: &mut [Frame<'_>], parent: Option<usize>, mut trail: GpmState) {
    let Some(owner) = parent else {
        return;
    };
    let Some(Frame::Qpp(parent_level)) = frames.get_mut(owner) else {
        unreachable!("a descent-pushed level finishes on its parent");
    };
    match parent_level.phase {
        QppPhase::WaitingChild => {
            trail.nodes.truncate(parent_level.marks.0);
            trail.rels.truncate(parent_level.marks.1);
            parent_level.phase = QppPhase::Body(trail);
        }
        _ => unreachable!("a descent-pushed level finishes on a WaitingChild parent"),
    }
}
