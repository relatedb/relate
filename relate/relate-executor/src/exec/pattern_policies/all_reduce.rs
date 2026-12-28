//! The MATCH-WHERE allReduce inliner: which inline `WHERE` conjuncts of a
//! quantified pattern are group aggregation references the walk can
//! evaluate per iteration — the pattern_policies directory's inliner
//! member (REL8-4008: split out of the policy hub beside `prebound` and
//! `reduce`).

use std::collections::HashSet;

use relate_ir::{
    each_element_binding_name, Expr, PathPattern, PatternElement, QuantifiedPathPattern,
};
use relate_names::SmallName;

use super::gpm_group_names;

use crate::eval::expr_vars;
use crate::row::Row;

/// One inlined allReduce conjunct of the MATCH WHERE: the accumulator
/// state is advanced one element per quantification iteration and the
/// branch is pruned when a prefix predicate is false. Extraction
/// ([`inlined_all_reduces`]) guarantees the per-prefix values equal the
/// post-filter's per-element values, so the pruning is exact.
pub(crate) struct InlinedAllReduce<'c> {
    /// The quantified group the fold runs over (`v IN <group>`). The
    /// name fields ride the IR's representation (ADR-0509 stage 3).
    pub(crate) group: &'c SmallName,
    pub(crate) accumulator: &'c SmallName,
    pub(crate) initial: &'c Expr,
    pub(crate) ident: &'c SmallName,
    pub(crate) expression: &'c Expr,
    pub(crate) predicate: &'c Expr,
}

/// The MATCH-WHERE allReduce conjuncts this pattern's quantified
/// expansions can evaluate mid-path. A conjunct qualifies when:
///
/// * it is a top-level `AND` conjunct — a lone failure of it rejects the
///   row, so pruning on its prefix verdicts only removes rows the
///   post-filter (still in place) would drop;
/// * its list is a bare variable accumulated by exactly one quantified
///   element of this pattern, and is not that element's subpath variable
///   (whose per-iteration value is a constructed path, not an iteration
///   row binding);
/// * every name the update/predicate references besides the accumulator
///   and the loop variable — which the fold binds before evaluating
///   either, exactly as the post-filter does — and every name the
///   initial references (the accumulator and loop variable included: the
///   initial runs on the entering walk row, before the fold binds them,
///   so a reference there can read a CIP-28 null pre-binding the
///   post-filter's completed row does not hold) is bound before the
///   quantification — the entering row or earlier elements of the
///   pattern — so the mid-path values equal the post-filter's values
///   exactly. A name bound later (the pattern's end node, the path
///   variable, another group list) disqualifies the conjunct; it stays a
///   post-filter.
///
/// Also the frontier matcher arm's allReduce gate
/// (exec/kernels/frontier_match.rs): it reads the exact specs the GPM
/// engine would run against the same row, so its answer there is exact.
pub(crate) fn inlined_all_reduces<'c>(
    path: &PathPattern,
    row: &Row,
    conjuncts: &'c [Expr],
) -> Vec<InlinedAllReduce<'c>> {
    // A selective path selector chooses among the pattern's full candidate set
    // (a MATCH-WHERE predicate narrows the already-selected path), so the
    // mid-path pruning must stand down — the same selector gate the early
    // conjuncts take (`gpm/early`).
    if path.has_selective_selector() {
        return Vec::new();
    }
    let quantifieds: Vec<&QuantifiedPathPattern> = path
        .elements
        .iter()
        .filter_map(|element| match element {
            PatternElement::Quantified(qpp) => Some(qpp),
            _ => None,
        })
        .collect();
    if quantifieds.is_empty() {
        return Vec::new();
    }
    let group_names: Vec<Vec<String>> = quantifieds
        .iter()
        .map(|qpp| {
            let mut names = Vec::new();
            gpm_group_names(&qpp.elements, &mut names);
            names
        })
        .collect();
    let mut out = Vec::new();
    // The names bound entering each element, walked left to right: the
    // row's own keys plus every binding the earlier elements make.
    let mut bound: HashSet<String> = row.keys().cloned().collect();
    for element in &path.elements {
        if let PatternElement::Quantified(qpp) = element {
            let mut groups = Vec::new();
            gpm_group_names(&qpp.elements, &mut groups);
            for expr in conjuncts {
                if let Some(spec) = inlinable_over(expr, qpp, &groups, &group_names, &bound) {
                    out.push(spec);
                }
            }
        }
        element_binding_names(element, &mut bound);
    }
    out
}

/// The conjunct as an inlinable spec over `qpp`'s groups, or `None` when
/// any of the qualification rules above fails.
fn inlinable_over<'c>(
    expr: &'c Expr,
    qpp: &QuantifiedPathPattern,
    groups: &[String],
    all_group_names: &[Vec<String>],
    bound: &HashSet<String>,
) -> Option<InlinedAllReduce<'c>> {
    let Expr::AllReduce {
        accumulator,
        initial,
        ident,
        list,
        expression,
        predicate,
    } = expr
    else {
        return None;
    };
    let group = match &**list {
        Expr::Variable(name) => name,
        _ => return None,
    };
    // This quantification accumulates the group, and exactly one
    // quantification in the pattern does (a shape shared with another
    // would leave the post-filter reading the other's elements; the
    // planner's group-variable reuse rules already forbid it — this keeps
    // the inliner's premise local to the pattern).
    if !groups.iter().any(|name| group == name.as_str()) {
        return None;
    }
    if all_group_names
        .iter()
        .filter(|names| names.iter().any(|name| group == name.as_str()))
        .count()
        != 1
    {
        return None;
    }
    // The subpath variable's per-iteration value is a constructed path;
    // the other group variables' values are iteration row bindings.
    if qpp.subpath_variable.as_ref() == Some(group) {
        return None;
    }
    for part in [&**expression, &**predicate] {
        if !refs_only_bound_names(part, accumulator, ident, bound) {
            return None;
        }
    }
    if !initial_refs_only_bound_names(initial, accumulator, ident, bound) {
        return None;
    }
    Some(InlinedAllReduce {
        group,
        accumulator,
        initial,
        ident,
        expression,
        predicate,
    })
}

/// Whether every name `expr` references besides the accumulator and the
/// loop variable is already bound (`bound`) — the mid-path evaluation
/// then reads the same values the post-filter's evaluation reads. Sound
/// for the update and the predicate only: the fold binds the accumulator
/// and the loop variable before evaluating either, mid-path exactly as
/// the post-filter's `eval_all_reduce` does.
fn refs_only_bound_names(
    expr: &Expr,
    accumulator: &SmallName,
    ident: &SmallName,
    bound: &HashSet<String>,
) -> bool {
    let mut vars = HashSet::new();
    expr_vars(expr, &mut vars);
    accumulator.with_str(|text| {
        vars.remove(text);
    });
    ident.with_str(|text| {
        vars.remove(text);
    });
    vars.iter().all(|name| bound.contains(name))
}

/// Whether the allReduce's `initial` is stable mid-path: it references
/// neither the accumulator nor the loop variable, and every name it does
/// reference is already bound (`bound`). The `initial` is evaluated on
/// the entering walk row — before the fold binds either name — so a
/// reference to one of them reads whatever that row holds: a CIP-28
/// non-local singleton (a name referenced inside the quantification and
/// declared later in the pattern, e.g. the pattern's end node) is
/// pre-bound to null there (ADR-0335) while the post-filter's completed
/// row holds the pattern's final binding. The two `initial` values then
/// disagree and the mid-path fold tracks a different accumulator than
/// the post-filter's, so any such reference disqualifies the conjunct —
/// it stays a post-filter (review round 1, the `total = size(b.id)`
/// reproducer with `b` the end node).
fn initial_refs_only_bound_names(
    initial: &Expr,
    accumulator: &SmallName,
    ident: &SmallName,
    bound: &HashSet<String>,
) -> bool {
    let mut vars = HashSet::new();
    expr_vars(initial, &mut vars);
    if accumulator.with_str(|text| vars.contains(text))
        || ident.with_str(|text| vars.contains(text))
    {
        return false;
    }
    vars.iter().all(|name| bound.contains(name))
}

/// The names one pattern element binds, as a set — [`each_element_binding_name`]
/// collected, the spelling the mid-path inliner's binding walk reads.
fn element_binding_names(element: &PatternElement, out: &mut HashSet<String>) {
    each_element_binding_name(element, &mut |name| {
        out.insert(name.to_string());
    });
}
