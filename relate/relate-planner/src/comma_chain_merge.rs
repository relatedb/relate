//! Planner rewrites for `REL8-2351`:
//!
//! 1. **Pass-through `WITH` erasure between `MATCH` clauses**
//!    (`erase_passthrough_with_between_matches`): when two plain `MATCH`
//!    clauses are separated only by an unrenamed, non-filtering,
//!    non-aggregating pass-through `WITH v1, v2, ...`, their relationship
//!    type sets are explicit and strictly disjoint (preserving openCypher's
//!    per-`MATCH` relationship-uniqueness scope), no variable dropped by the
//!    `WITH` is rebound in the second `MATCH`, and no downstream clause before
//!    the next scope barrier uses `*`, the two `MATCH` clauses merge into one
//!    `MATCH` with `AND`-combined `WHERE`.
//! 2. **Comma-pattern-to-chain merge** (`merge_comma_patterns_to_chain`):
//!    inside any plain `MATCH` clause, two fixed-length compact chains sharing
//!    a boundary endpoint variable (`(p)-[:R1]->(a), (p)-[:R2]->(b)`) splice
//!    into a single linear chain (`(b)<-[:R2]-(p)-[:R1]->(a)`), flipping one
//!    or both ends via `reverse_path` (guarded by `can_reverse_path`) and
//!    merging the shared boundary node via [`NodePattern::merged_with`].
//!    Both patterns were already in the same `MATCH`, so relationship
//!    uniqueness is unchanged, and the single chain unlocks `MorselPipeline` /
//!    `MorselAgg` instead of falling back to `Walker`.

use std::collections::HashSet;

use relate_ir::{
    clause_read_vars, is_agg_expr, path_pattern_vars, BinaryOp, Clause, Expr, MatchMode,
    PathPattern, PatternElement,
};
use relate_names::SmallName;

use crate::order::{can_reverse_path, reverse_path};

/// Collect all explicit relationship type names of a plain `MATCH` clause
/// (along with its `MatchMode`). Returns `None` if any pattern has an untyped
/// relationship (`-[r]->`), variable-length / quantified / GPM elements, or a
/// `SEARCH` clause.
fn explicit_rel_types(clause: &Clause) -> Option<(MatchMode, HashSet<String>)> {
    let Clause::Match {
        optional: false,
        patterns,
        match_mode,
        using_index,
        using_join,
        search: None,
        ..
    } = clause
    else {
        return None;
    };
    if patterns.is_empty() || !using_index.is_empty() || !using_join.is_empty() {
        return None;
    }
    let mut types = HashSet::new();
    for p in patterns {
        if p.has_path_name()
            || p.selector.is_some()
            || p.is_shortest_path_function
            || p.needs_gpm()
            || !p.has_compact_alternating_elements()
        {
            return None;
        }
        for rel in &p.rels {
            if rel.types.is_empty() || rel.var_length || rel.quantified {
                return None;
            }
            for (name, _) in &rel.types {
                types.insert(name.to_string());
            }
        }
    }
    Some((*match_mode, types))
}

/// Collect all variable names bound by a `MATCH` clause's patterns.
fn match_bound_vars(clause: &Clause) -> HashSet<String> {
    let mut vars = HashSet::new();
    if let Clause::Match { patterns, .. } = clause {
        for p in patterns {
            for v in path_pattern_vars(p) {
                vars.insert(v.to_string());
            }
        }
    }
    vars
}

/// If `clause` is a pure unrenamed pass-through `WITH v1, v2, ...` (no
/// `DISTINCT`, `GROUP BY`, `ORDER BY`, `SKIP`, `LIMIT`, `WHERE`, aggregates,
/// `*`, or renaming), return the set of kept variable names.
fn passthrough_with_vars(clause: &Clause) -> Option<HashSet<String>> {
    let Clause::With {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
        where_clause: None,
        ..
    } = clause
    else {
        return None;
    };
    if items.is_empty() || !order.is_empty() {
        return None;
    }
    let mut kept = HashSet::with_capacity(items.len());
    for item in items {
        if is_agg_expr(&item.expr) {
            return None;
        }
        let Expr::Variable(v) = &item.expr else {
            return None;
        };
        if let Some(alias) = &item.alias {
            if alias != v {
                return None;
            }
        }
        kept.insert(v.to_string());
    }
    Some(kept)
}

/// True if any clause in `tail` before the next scope barrier (`WITH` / `RETURN`)
/// carries an `Expr::Star` projection item (which would expose variables that
/// an erased `WITH` had dropped).
fn tail_has_star_before_scope_barrier(tail: &[Clause]) -> bool {
    for clause in tail {
        match clause {
            Clause::With { items, .. } | Clause::Return { items, .. } => {
                if items.iter().any(|p| matches!(p.expr, Expr::Star)) {
                    return true;
                }
                return false;
            }
            _ => {}
        }
    }
    false
}

fn and_where(a: Option<Expr>, b: Option<Expr>) -> Option<Expr> {
    match (a, b) {
        (None, other) | (other, None) => other,
        (Some(left), Some(right)) => Some(Expr::Binary {
            left: Box::new(left),
            op: BinaryOp::And,
            right: Box::new(right),
        }),
    }
}

/// Erase pure pass-through `WITH` clauses sitting between two plain `MATCH`
/// clauses with strictly disjoint explicit relationship types (preserving
/// per-`MATCH` relationship uniqueness). Runs on row-free parts
/// (`!facts.entering_rows`).
pub(crate) fn erase_passthrough_with_between_matches(clauses: &mut Vec<Clause>) {
    let mut i = 0;
    while i + 2 < clauses.len() {
        let can_merge = (|| -> bool {
            let Some((mode1, t1)) = explicit_rel_types(&clauses[i]) else {
                return false;
            };
            let Some(kept) = passthrough_with_vars(&clauses[i + 1]) else {
                return false;
            };
            let Some((mode2, t2)) = explicit_rel_types(&clauses[i + 2]) else {
                return false;
            };
            // MatchMode and relationship-uniqueness preservation: both clauses
            // must share the same MatchMode and have disjoint explicit rel-type
            // sets so no relationship can ever match both clauses.
            if mode1 != mode2 || t1.is_empty() || t2.is_empty() || !t1.is_disjoint(&t2) {
                return false;
            }
            // Do not expose dropped variables via a downstream `RETURN *` / `WITH *`.
            if tail_has_star_before_scope_barrier(&clauses[i + 3..]) {
                return false;
            }
            // Collect all variables in scope before `WITH` (`clauses[0..=i]`).
            // Decline if any non-MATCH/non-WITH binder (e.g. UNWIND, CALL,
            // LOAD CSV) sits in scope so a dropped binding cannot be missed.
            let mut in_scope = HashSet::new();
            for c in &clauses[..=i] {
                match c {
                    Clause::Match { .. } => in_scope.extend(match_bound_vars(c)),
                    Clause::With { items, .. } => {
                        let mut next = HashSet::new();
                        for item in items {
                            if matches!(item.expr, Expr::Star) {
                                next.extend(in_scope.iter().cloned());
                            } else if let Some(a) = &item.alias {
                                next.insert(a.to_string());
                            } else if let Expr::Variable(v) = &item.expr {
                                next.insert(v.to_string());
                            }
                        }
                        in_scope = next;
                    }
                    _ => return false,
                }
            }
            let dropped: HashSet<String> = in_scope.difference(&kept).cloned().collect();
            if !dropped.is_empty() {
                // If `MATCH 2` binds or reads any variable dropped by `WITH`,
                // erasing `WITH` would change variable capture / join semantics.
                let m2_bound = match_bound_vars(&clauses[i + 2]);
                if !dropped.is_disjoint(&m2_bound) {
                    return false;
                }
                let mut m2_reads = HashSet::new();
                clause_read_vars(&clauses[i + 2], &mut m2_reads);
                if !dropped.is_disjoint(&m2_reads) {
                    return false;
                }
            }
            true
        })();

        if !can_merge {
            i += 1;
            continue;
        }

        let Clause::Match {
            patterns: p2,
            where_clause: w2,
            ..
        } = clauses.remove(i + 2)
        else {
            unreachable!("explicit_rel_types verified clauses[i + 2] is Clause::Match");
        };
        clauses.remove(i + 1);
        let Clause::Match {
            patterns: p1,
            where_clause: w1,
            ..
        } = &mut clauses[i]
        else {
            unreachable!("explicit_rel_types verified clauses[i] is Clause::Match");
        };
        p1.extend(p2);
        *w1 = and_where(w1.take(), w2);
    }
}

/// Whether `pattern` is a plain fixed-length compact chain eligible for
/// comma-pattern-to-chain splicing.
fn is_spliceable_chain(pattern: &PathPattern) -> bool {
    !pattern.has_path_name()
        && pattern.selector.is_none()
        && pattern.where_clause.is_none()
        && !pattern.is_shortest_path_function
        && !pattern.needs_gpm()
        && pattern.has_compact_alternating_elements()
        && pattern.nodes.len() >= 2
        && pattern.nodes.len() == pattern.rels.len() + 1
        && pattern.rels.iter().all(|r| !r.var_length && !r.quantified)
}

fn boundary_var(pattern: &PathPattern, at_end: bool) -> Option<&SmallName> {
    if at_end {
        pattern.nodes.last()?.variable.as_ref()
    } else {
        pattern.nodes.first()?.variable.as_ref()
    }
}

/// Splice `right` onto the tail of `left` when `left.nodes.last()` and
/// `right.nodes.first()` share the same variable and merge via
/// [`NodePattern::merged_with`].
fn splice_tail_to_head(mut left: PathPattern, mut right: PathPattern) -> Option<PathPattern> {
    let last_idx = left.nodes.len() - 1;
    let merged_node = left.nodes[last_idx].merged_with(&right.nodes[0])?;
    left.nodes[last_idx] = merged_node;
    left.rels.extend(right.rels);
    left.nodes.extend(right.nodes.drain(1..));
    if !left.elements.is_empty() {
        let mut elements = Vec::with_capacity(left.nodes.len() + left.rels.len());
        for (idx, node) in left.nodes.iter().enumerate() {
            elements.push(PatternElement::Node(node.clone()));
            if let Some(rel) = left.rels.get(idx) {
                elements.push(PatternElement::Relationship(rel.clone()));
            }
        }
        left.elements = elements;
    }
    Some(left)
}

/// Try to merge one pair of spliceable comma-separated chains in `patterns`
/// that share a boundary endpoint variable.
fn merge_one_comma_pair(patterns: &mut Vec<PathPattern>, bound: &HashSet<String>) -> bool {
    let bound_view = |name: &str| bound.contains(name);
    for i in 0..patterns.len() {
        if !is_spliceable_chain(&patterns[i]) {
            continue;
        }
        for j in (i + 1)..patterns.len() {
            if !is_spliceable_chain(&patterns[j]) {
                continue;
            }
            // Check all 4 boundary orientations: (left_at_end, right_at_end).
            let orientations = [(true, false), (false, false), (true, true), (false, true)];
            for (left_end, right_end) in orientations {
                let Some(lv) = boundary_var(&patterns[i], left_end) else {
                    continue;
                };
                let Some(rv) = boundary_var(&patterns[j], right_end) else {
                    continue;
                };
                if lv != rv {
                    continue;
                }
                let need_rev_left = !left_end;
                let need_rev_right = right_end;
                if (need_rev_left && !can_reverse_path(&patterns[i], &bound_view))
                    || (need_rev_right && !can_reverse_path(&patterns[j], &bound_view))
                {
                    continue;
                }
                let mut left = patterns[i].clone();
                let mut right = patterns[j].clone();
                if need_rev_left {
                    reverse_path(&mut left);
                }
                if need_rev_right {
                    reverse_path(&mut right);
                }
                if let Some(spliced) = splice_tail_to_head(left, right) {
                    patterns[i] = spliced;
                    patterns.remove(j);
                    return true;
                }
            }
        }
    }
    false
}

/// Greedily splice comma-separated chains sharing a boundary endpoint variable
/// within every plain `MATCH` clause in `clauses` when the entire clause
/// collapses into a single linear chain (unlocking `MorselPipeline` without
/// distorting greedy multi-pattern ordering on clauses that retain un-spliced
/// var-length or disconnected arms).
pub(crate) fn merge_comma_patterns_to_chain(clauses: &mut [Clause]) {
    let mut bound = HashSet::new();
    for clause in clauses.iter_mut() {
        if let Clause::Match {
            optional: false,
            patterns,
            search: None,
            ..
        } = clause
        {
            if patterns.len() >= 2 {
                let mut candidate = patterns.clone();
                while candidate.len() >= 2 && merge_one_comma_pair(&mut candidate, &bound) {}
                if candidate.len() == 1 {
                    *patterns = candidate;
                }
            }
        }
        match clause {
            Clause::Match { patterns, .. } => {
                for p in patterns {
                    for v in path_pattern_vars(p) {
                        bound.insert(v.to_string());
                    }
                }
            }
            Clause::With { items, .. } => {
                let mut next = HashSet::new();
                for item in items {
                    if matches!(item.expr, Expr::Star) {
                        next.extend(bound.iter().cloned());
                    } else if let Some(a) = &item.alias {
                        next.insert(a.to_string());
                    } else if let Expr::Variable(v) = &item.expr {
                        next.insert(v.to_string());
                    }
                }
                bound = next;
            }
            _ => {}
        }
    }
}
