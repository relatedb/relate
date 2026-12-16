//! Greedy MATCH pattern ordering and selective-path sibling deferral.
//!
//! Each step picks the lowest-[`PendingPriority`] pending patterns
//! (inline-ready first, selective path patterns waiting behind any remaining
//! constraining non-selective sibling, then connected before disconnected once
//! a seed exists — LABS-157), prices orientation only within that winning
//! class, and breaks ties by [`CandidateKey`] (cheaper walk, then written
//! order).

use std::collections::HashSet;

use relate_ir::{Expr, PathPattern};

use crate::stats::PatternStats;

use super::choose_orientation;
use super::estimate::{where_conjuncts_of, Bound};
use super::reverse::{inline_refs_need_peer, pattern_inline_refs, pattern_own_vars, reverse_path};

struct PendingPattern {
    written: usize,
    path: PathPattern,
    inline_refs: HashSet<String>,
    own_vars: HashSet<String>,
    /// Canonical variable mention set (`relate_ir::path_pattern_mentions`),
    /// computed once at construction so every connectivity and component scan
    /// reads the same set.
    mentions: HashSet<String>,
    /// For selective patterns, the pattern's constraining connected component:
    /// its own mention set (`mentions`) plus every transitively connected
    /// non-inline-dependent non-selective sibling's mentions (also bridging
    /// through clause `WHERE` conjunct variables for `shortestPath()` /
    /// `allShortestPaths()`). Empty for non-selective patterns.
    constraining_vars: HashSet<String>,
}

impl PendingPattern {
    fn from_path(written: usize, path: PathPattern) -> Self {
        let inline_refs = pattern_inline_refs(&path);
        let own_vars = pattern_own_vars(&path);
        let mut mentions = HashSet::new();
        relate_ir::path_pattern_mentions(&path, &mut mentions);
        Self {
            written,
            path,
            inline_refs,
            own_vars,
            mentions,
            constraining_vars: HashSet::new(),
        }
    }

    fn touches(&self, bound: Bound<'_>) -> bool {
        self.mentions.iter().any(|var| bound(var.as_str()))
    }

    fn mentions_any(&self, vars: &HashSet<String>) -> bool {
        self.mentions.iter().any(|var| vars.contains(var))
    }
}

/// Selection priority class for a pending pattern (smaller wins).
///
/// Field declaration order *is* the lexicographic precedence order:
/// 1. `inline_blocked`: inline-ready patterns run before any pattern whose
///    inline predicates reference an unbound variable owned by another pending
///    peer (cyclic cross-pattern inline refs tie here and fall back to cost /
///    written order; they are invalid Cypher and surface as `UndefinedVariable`
///    at execution).
/// 2. `waiting_for_sibling`: selective path patterns (`shortestPath()`,
///    `allShortestPaths()`, `ANY SHORTEST`, …) wait while any inline-ready
///    non-selective sibling pattern in their constraining component is still
///    pending (shared pattern variables for all selective selectors, plus
///    clause `WHERE` conjuncts for function spellings where `WHERE` governs
///    51N23 pair dropping and search filtering — REL8-3646). Unrelated
///    disconnected siblings do not hold a connected selective pattern back.
/// 3. `disconnected`: once a seed has been chosen, patterns sharing a variable
///    with the already-bound set run before disconnected ones (LABS-157).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PendingPriority {
    inline_blocked: bool,
    waiting_for_sibling: bool,
    disconnected: bool,
}

/// Tie-breaker inside the winning [`PendingPriority`] class (smaller wins):
/// cheaper estimated walk first, then written order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateKey {
    cost: u128,
    written: usize,
}

/// Winning pending candidate for one greedy step: separates the ordering key
/// (`priority`, `key`) from the selected payload (`index`, `reversed`).
struct Winner {
    priority: PendingPriority,
    key: CandidateKey,
    index: usize,
    reversed: bool,
}

/// Every pending peer of `pending[index]` alongside its slice index.
fn peers(
    pending: &[PendingPattern],
    index: usize,
) -> impl Iterator<Item = (usize, &PendingPattern)> {
    pending.iter().enumerate().filter(move |&(j, _)| j != index)
}

fn is_inline_blocked(pending: &[PendingPattern], index: usize, bound: Bound<'_>) -> bool {
    let item = &pending[index];
    peers(pending, index).any(|(_, peer)| {
        inline_refs_need_peer(&item.inline_refs, &item.own_vars, &peer.own_vars, bound)
    })
}

fn is_waiting_for_sibling(
    pending: &[PendingPattern],
    index: usize,
    inline_blocked: &[bool],
) -> bool {
    let item = &pending[index];
    if !item.path.has_selective_selector() {
        return false;
    }
    peers(pending, index).any(|(j, peer)| {
        !inline_blocked[j]
            && !peer.path.has_selective_selector()
            && peer.mentions_any(&item.constraining_vars)
    })
}

fn absorb(into: &mut HashSet<String>, group: &HashSet<String>) -> bool {
    if !group.iter().any(|var| into.contains(var)) {
        return false;
    }
    let before = into.len();
    into.extend(group.iter().cloned());
    into.len() > before
}

fn constraining_vars_for(
    pending: &[PendingPattern],
    index: usize,
    prebound: Bound<'_>,
    where_conjuncts: &[&Expr],
) -> HashSet<String> {
    let item = &pending[index];
    // For `shortestPath()` / `allShortestPaths()` (`is_shortest_path_function`),
    // every clause-level `WHERE` conjunct is semantically live during the
    // search: `PairFilter` evaluates all ready endpoint conjuncts (equalities,
    // inequalities, comparisons) before raising 51N23 `ShortestPathCommonEndNodes`,
    // and `PathFilter` evaluates path-reading conjuncts during path selection.
    // Keyword selective selectors (`ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST k`,
    // …) allow common end nodes and treat clause `WHERE` as a post-filter, so
    // they defer only for siblings coupled through shared pattern variables and
    // never force an unselective `WHERE`-only sibling ahead of a connected search.
    let where_vars: Vec<HashSet<String>> = if item.path.is_shortest_path_function {
        where_conjuncts
            .iter()
            .map(|expr| {
                let mut vars = HashSet::new();
                relate_ir::expr_vars(expr, &mut vars);
                vars
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut groups: Vec<&HashSet<String>> = where_vars.iter().collect();
    for (_, peer) in peers(pending, index) {
        if !peer.path.has_selective_selector()
            && !inline_refs_need_peer(&peer.inline_refs, &peer.own_vars, &item.own_vars, prebound)
        {
            groups.push(&peer.mentions);
        }
    }
    let mut vars = item.mentions.clone();
    loop {
        let mut grew = false;
        for group in &groups {
            grew |= absorb(&mut vars, group);
        }
        if !grew {
            break;
        }
    }
    vars
}

fn populate_selective_constraining_vars(
    pending: &mut [PendingPattern],
    prebound: &HashSet<String>,
    where_conjuncts: &[&Expr],
) {
    let prebound_view = |name: &str| prebound.contains(name);
    for i in 0..pending.len() {
        if pending[i].path.has_selective_selector() {
            let vars = constraining_vars_for(pending, i, &prebound_view, where_conjuncts);
            pending[i].constraining_vars = vars;
        }
    }
}

fn apply_orientation(path: &mut PathPattern, reversed: bool) {
    if reversed {
        reverse_path(path);
    }
}

/// Select the winning pending pattern for one greedy step.
///
/// Requires `pending` and `priorities` to be non-empty and equal in length;
/// seeds index 0 directly and skips orientation pricing for any candidate
/// strictly worse in [`PendingPriority`].
fn step_winner(
    pending: &[PendingPattern],
    priorities: &[PendingPriority],
    bound: Bound<'_>,
    where_conjuncts: &[&Expr],
    stats: &dyn PatternStats,
) -> Winner {
    debug_assert_eq!(pending.len(), priorities.len());
    let evaluate = |index: usize, item: &PendingPattern, priority: PendingPriority| {
        let (reversed, cost) = choose_orientation(&item.path, bound, where_conjuncts, stats);
        Winner {
            priority,
            key: CandidateKey {
                cost,
                written: item.written,
            },
            index,
            reversed,
        }
    };

    let mut best = evaluate(0, &pending[0], priorities[0]);
    for (index, (item, &priority)) in pending.iter().zip(priorities).enumerate().skip(1) {
        if priority > best.priority {
            continue;
        }
        let candidate = evaluate(index, item, priority);
        if (candidate.priority, candidate.key) < (best.priority, best.key) {
            best = candidate;
        }
    }
    best
}

/// Greedy pattern ordering governed by [`PendingPriority`]: each step picks
/// the lowest-priority-class pending patterns, prices orientation only within
/// that winning class, and breaks ties by [`CandidateKey`]. Orientation and
/// the bound set advance with every chosen pattern.
pub(crate) fn order_patterns(
    patterns: &mut Vec<PathPattern>,
    prebound: &HashSet<String>,
    where_clause: Option<&Expr>,
    stats: &dyn PatternStats,
) {
    let where_conjuncts = where_conjuncts_of(where_clause);
    // Allocation fast path for empty or single-pattern MATCH: orient in place
    // without cloning `prebound` or building per-pattern variable sets.
    match patterns.as_mut_slice() {
        [] => return,
        [path] => {
            let bound_view = |name: &str| prebound.contains(name);
            let (reversed, _) = choose_orientation(path, &bound_view, &where_conjuncts, stats);
            apply_orientation(path, reversed);
            return;
        }
        _ => {}
    }

    let mut bound = prebound.clone();
    let mut pending: Vec<PendingPattern> = std::mem::take(patterns)
        .into_iter()
        .enumerate()
        .map(|(written, path)| PendingPattern::from_path(written, path))
        .collect();
    populate_selective_constraining_vars(&mut pending, prebound, &where_conjuncts);

    let mut chosen = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let bound_view = |name: &str| bound.contains(name);
        let inline_blocked: Vec<bool> = (0..pending.len())
            .map(|index| is_inline_blocked(&pending, index, &bound_view))
            .collect();
        let priorities: Vec<PendingPriority> = (0..pending.len())
            .map(|index| PendingPriority {
                inline_blocked: inline_blocked[index],
                waiting_for_sibling: is_waiting_for_sibling(&pending, index, &inline_blocked),
                disconnected: !chosen.is_empty() && !pending[index].touches(&bound_view),
            })
            .collect();
        let winner = step_winner(&pending, &priorities, &bound_view, &where_conjuncts, stats);
        let PendingPattern {
            mut path, own_vars, ..
        } = pending.remove(winner.index);
        apply_orientation(&mut path, winner.reversed);
        bound.extend(own_vars);
        chosen.push(path);
    }
    *patterns = chosen;
}
