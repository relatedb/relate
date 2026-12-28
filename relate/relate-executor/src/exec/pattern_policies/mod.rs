//! The pattern-policy family's exec-level home: the family-neutral
//! policies the GPM engine (`exec/gpm/`), the expand/match clause sites,
//! and the frontier family (`exec/kernels/`) all consult — hoisted out
//! of `gpm/` so the shared facts live in the lowest module every
//! consumer already reaches (and `expand`'s and `gpm`'s mutual imports
//! stop cycling). One spelling per policy — a move, or the merge of
//! spellings that had drifted, never a second spelling:
//!
//! - [`gpm_group_names`] and [`gpm_group_vocabulary`] — the
//!   rebinding-name vocabulary of a quantified group, the element-level
//!   spelling and the whole-group one that adds the group's own subpath
//!   variable;
//! - [`node_occurrence_counts`] — the node-variable occurrence counts
//!   of one path pattern, the repeated-variable fact (REL8-2023 issue
//!   21) the walk compiler's scan-gate rule and the count-only
//!   recognizer's shape guard both read;
//! - the pre-bound row rules — the null half and the entity-type half —
//!   are the directory's `prebound` member, the row-rules family home;
//!   the reduce tail (what a row that passed the checks becomes) is the
//!   directory's `reduce` member.
//! - [`gpm_path_mode_allows`] and [`path_mode_requires_unique_rels`] —
//!   the per-path mode check table and its uniqueness half;
//! - [`inlined_all_reduces`] and [`InlinedAllReduce`] — the MATCH-WHERE
//!   allReduce inliner's extraction, the spec the mid-path pruning and
//!   the frontier matcher arm's hard decline both read;
//! - [`reduce_row`] — the per-row reduce tail every complete candidate
//!   runs (the reduce's deferred inline predicates, its WHERE, then its
//!   projection), the one spelling the GPM engine's materializing sink, its
//!   cap rider's Cap arm, the walk's own `CollectSink`, and the
//!   frontier family's rider wiring share — with its spec bundle
//!   [`MatchReduce`], the tail-as-one-state-model [`MatchTail`], and
//!   the matched-rows payload [`Matched`] (moved from `expand` beside
//!   it, the home every consumer already reaches).
//!
//! The candidate-filter policy (the inline element predicates plus the
//! WHERE gate) lives in its own one home, `eval/predicates.rs`
//! (`crate::eval`'s row-predicate family, LABS-668 slice 1) — never
//! duplicated here. GPM-only policies (the
//! node binding `gpm_bind_node`, the pinned-or-fresh classification
//! `prebound`, the unbounded DFS cap `unbounded_dfs_cap`) live in
//! `exec/gpm/mod.rs`, the parent every gpm consumer already reaches —
//! this home is for policies with consumers outside the GPM engine.
//!
//! The path-name binding family — `bind_path_names` with its rung pair
//! (`path_name_rung`, `memoized_path_rung`) — moved one tier down, to
//! `crate::pattern_walk`: both walk engines read it (the eval walker's
//! terminal `bind_eval_path` among the consumers), so its home is the
//! crate's lowest shared tier, not this exec-level one.

use std::collections::{HashMap, HashSet};

use relate_core::{NodeId, RelId};
use relate_ir::{
    each_group_binding_name, PathMode, PathPattern, PatternElement, PatternPayload,
    QuantifiedPathPattern,
};
use relate_names::SmallName;

/// The names a quantified group's inner elements bind *as elements*: the
/// variables of its inner node and rel elements plus the nested groups'
/// subpath variables — the element-level half of the rebinding-name
/// vocabulary, whose whole-element form is
/// [`each_element_binding_name`] (it also walks a nested group's inner
/// names, which element (`gpm_group_names`) is not the spelling of).
/// The consumers whose vocabulary ends there read this spelling directly,
/// each for a stated reason: the allReduce inliner's group lists (the
/// group's own subpath variable is a constructed path, not an iteration
/// row binding, and is excluded as one) and the frontier emission's group
/// lists (a subpath variable declines upstream at the NFA compile). Every
/// consumer that needs the group's own subpath variable too reads
/// [`gpm_group_vocabulary`] — never a hand-rolled append beside this one.
pub(crate) fn gpm_group_names(elements: &[PatternElement], out: &mut Vec<String>) {
    for element in elements {
        if let Some(name) = PatternPayload::of(element).variable() {
            push_new(out, name);
        }
    }
}

/// The rebinding-name vocabulary of one quantified group:
/// [`gpm_group_names`] over its inner elements plus the group's own
/// subpath variable — the one spelling every full-vocabulary consumer
/// reads: the accumulated names the GPM quantified expansion rebinds
/// (`gpm/qpp`), the early conjunct gate's rebinding classification
/// (`gpm/early`), the frontier matcher arm's hard decline
/// (exec/kernels/frontier_match.rs), and the pattern walk's
/// element-binding accumulation ([`element_binding_names`]). The
/// element-level signature of [`gpm_group_names`] cannot see the subpath
/// variable (it lives on the quantified pattern, not an inner element) —
/// this is the one home of that append, so no consumer hand-rolls a
/// second one beside it.
pub(crate) fn gpm_group_vocabulary(qpp: &QuantifiedPathPattern, out: &mut Vec<String>) {
    each_group_binding_name(qpp, &mut |name| push_new(out, name));
}

/// The vocabulary helpers' dedupe policy: a name already accumulated
/// stays put — one binding per name, first spelling wins.
fn push_new(out: &mut Vec<String>, name: &SmallName) {
    // Text render: the accumulated vocabulary is the String scope domain.
    if !out.iter().any(|n| name == n.as_str()) {
        out.push(name.to_string());
    }
}

/// Node-variable occurrence counts of one path pattern — the one home
/// of the repeated-variable fact (REL8-2023 issue 21), which the walk
/// compiler's scan-gate rule (`predicate_spec::PathVars::of`) and the
/// count-only recognizer's shape guard (`shortcut_common::node_vars_unique`)
/// both read: a variable on more than one node entry of the path (a
/// cycle closing onto it) never takes a scan gate.
pub(crate) fn node_occurrence_counts(pattern: &PathPattern) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for np in &pattern.nodes {
        if let Some(v) = &np.variable {
            *counts.entry(v.to_string()).or_default() += 1;
        }
    }
    counts
}

/// The one path-mode → relationship-uniqueness policy: the modes whose
/// semantics need the walk to reject a relationship it already used
/// (LABS-668 slice 1's extraction). The DFS walk's `enforce_unique` gate
/// and [`gpm_path_mode_allows`] both read it.
pub(crate) fn path_mode_requires_unique_rels(mode: PathMode) -> bool {
    matches!(mode, PathMode::Trail | PathMode::Acyclic | PathMode::Simple)
}

/// The per-path mode check: whether a walked path's nodes and rels
/// satisfy the written mode — the one table the GPM engine's per-path
/// pipeline and the frontier emission's per-witness check both apply,
/// so an accepted row is accepted by the same predicate both ways. The
/// check is identity-only, so it reads the path as id sequences: the
/// GPM walk's own id slices (`GpmState`) as-is, the frontier's
/// materialized records projected to their ids.
pub(crate) fn gpm_path_mode_allows(
    mode: Option<PathMode>,
    nodes: impl ExactSizeIterator<Item = NodeId> + Clone,
    rels: impl IntoIterator<Item = RelId>,
) -> bool {
    let mode = mode.unwrap_or(PathMode::Walk);
    if !path_mode_requires_unique_rels(mode) {
        return true;
    }
    match mode {
        PathMode::Walk => unreachable!("Walk carries no uniqueness requirement"),
        PathMode::Trail => {
            let mut seen = HashSet::new();
            rels.into_iter().all(|id| seen.insert(id))
        }
        PathMode::Acyclic => {
            let mut seen = HashSet::new();
            nodes.into_iter().all(|id| seen.insert(id))
        }
        // Simple = Trail's rel uniqueness AND Acyclic's node uniqueness
        // (the closing node may equal the first) — one total arm, so the
        // predicate is whole regardless of what the caller already
        // enforced (the walk's `enforce_unique` gate is an
        // optimization, not part of the mode's contract).
        PathMode::Simple => {
            let mut seen_rels = HashSet::new();
            if !rels.into_iter().all(|id| seen_rels.insert(id)) {
                return false;
            }
            let mut seen = HashSet::new();
            let first = nodes.clone().next();
            let last = nodes.len().saturating_sub(1);
            for (index, id) in nodes.enumerate() {
                if index == last && first == Some(id) {
                    continue;
                }
                if !seen.insert(id) {
                    return false;
                }
            }
            true
        }
    }
}

mod all_reduce;
mod prebound;
mod reduce;

pub(crate) use all_reduce::{inlined_all_reduces, InlinedAllReduce};
pub(crate) use prebound::{
    admit, binds_a_null_in_any, check_entering_prebound, check_prebound_entities,
};
pub(crate) use reduce::{reduce_row, MatchFold, MatchReduce, MatchTail, Matched, ReduceSink};
