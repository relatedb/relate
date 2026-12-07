//! Endpoint-label homogeneity and clean-adjacency proof helpers over
//! `Graph::count_stats` (ADR-0739).

use std::collections::HashMap;

use relate_ir::{Direction, LabelExpr, LabelScanShape, NodePattern};

use super::count_state::{CountDelta, RelCounts};
use super::Graph;

/// Proof from a consistency-windowed `CountStats` read that `O(1)` typed
/// adjacency lengths are exact and endpoint-label homogeneous for a directed
/// hop (ADR-0739).
#[derive(Clone, Copy, Debug)]
pub(crate) struct HomogeneityProof {
    /// Whether any type in the hop has at least one live self-loop.
    pub(crate) has_self_loops: bool,
    /// Monotonic `Graph::write_epoch` captured inside the consistency window;
    /// callers re-verify this after the `O(V)` degree loop so any concurrent
    /// write, commit, or abort causes a clean decline to the MVCC-versioned
    /// pipeline without ABA races.
    pub(crate) write_epoch: u64,
}

/// Resolved static label filter for a pattern node endpoint, used to prove
/// pairwise endpoint-label disjointness against `CountStats::label_set_counts`.
#[derive(Clone, Debug)]
pub(crate) enum EndpointLabelFilter {
    /// Unsatisfiable on the committed graph (e.g. requires an uninterned label
    /// or a disjunction with zero interned arms). Matches `∅`.
    Empty,
    /// Requires every label in `req` and, when `any_of` is `Some(disjuncts)`,
    /// at least one label in `disjuncts`. Empty `req` + `None` matches every
    /// live node.
    Match {
        req: Vec<u32>,
        any_of: Option<Vec<u32>>,
    },
}

impl EndpointLabelFilter {
    /// Unconstrained filter matching every live node (sound over-approximation
    /// for complex `LabelScanShape::All` expressions).
    #[inline]
    pub(crate) fn unconstrained() -> Self {
        Self::Match {
            req: Vec::new(),
            any_of: None,
        }
    }

    /// Resolve a pattern node's static label requirement against `graph`'s
    /// committed interner.
    ///
    /// Returns:
    /// - `None` when `pattern.label_scan()` is `LabelScanShape::All` (or an
    ///   unsupported label expression),
    /// - `Some(Self::Empty)` when a required label is uninterned or every
    ///   disjunction arm is uninterned (matches `∅` on the committed graph),
    /// - `Some(Self::Match { req, any_of })` with sorted, deduplicated label ids.
    pub(crate) fn resolve(graph: &Graph, pattern: &NodePattern) -> Option<Self> {
        enum ExprRes {
            Ok,
            Uninterned,
            Unsupported,
        }
        fn collect_expr(graph: &Graph, expr: &LabelExpr, req: &mut Vec<u32>) -> ExprRes {
            match expr {
                LabelExpr::Label(name) => match name.with_str(|t| graph.interned_label_id(t)) {
                    Some(id) => {
                        req.push(id);
                        ExprRes::Ok
                    }
                    None => ExprRes::Uninterned,
                },
                LabelExpr::And(items) if !items.is_empty() => {
                    for item in items {
                        match collect_expr(graph, item, req) {
                            ExprRes::Ok => {}
                            other => return other,
                        }
                    }
                    ExprRes::Ok
                }
                _ => ExprRes::Unsupported,
            }
        }

        let intern =
            |label: &relate_names::SmallName| label.with_str(|text| graph.interned_label_id(text));
        match pattern.label_scan() {
            LabelScanShape::Conjunction => {
                let mut req = Vec::with_capacity(pattern.labels.len());
                for (label, token) in &pattern.labels {
                    let Some(id) = token.id_or_else(|| intern(label)) else {
                        return Some(Self::Empty);
                    };
                    req.push(id);
                }
                if let Some(expr) = pattern.label_expr.as_ref() {
                    match collect_expr(graph, expr, &mut req) {
                        ExprRes::Ok => {}
                        ExprRes::Uninterned => return Some(Self::Empty),
                        ExprRes::Unsupported => return None,
                    }
                }
                req.sort_unstable();
                req.dedup();
                Some(Self::Match { req, any_of: None })
            }
            LabelScanShape::Disjunction(arms) => {
                let mut req = Vec::with_capacity(arms.base().len());
                for label in arms.base() {
                    let Some(id) = intern(label) else {
                        return Some(Self::Empty);
                    };
                    req.push(id);
                }
                let mut any_of = Vec::with_capacity(arms.disjuncts().len());
                for label in arms.disjuncts() {
                    if let Some(id) = intern(label) {
                        any_of.push(id);
                    }
                }
                if any_of.is_empty() {
                    return Some(Self::Empty);
                }
                req.sort_unstable();
                req.dedup();
                any_of.sort_unstable();
                any_of.dedup();
                Some(Self::Match {
                    req,
                    any_of: Some(any_of),
                })
            }
            LabelScanShape::All => None,
        }
    }

    #[inline]
    fn matches(&self, live_labels: &[u32]) -> bool {
        match self {
            Self::Empty => false,
            Self::Match { req, any_of } => {
                req.iter().all(|id| live_labels.contains(id))
                    && any_of
                        .as_ref()
                        .is_none_or(|disjuncts| disjuncts.iter().any(|id| live_labels.contains(id)))
            }
        }
    }
}

impl Graph {
    /// Record that `type_id`'s adjacency chunks may contain uncompacted
    /// tombstones or repositioned/reused hops until the next wholesale rebuild
    /// (ADR-0739).
    pub(super) fn mark_adj_type_dirty(&self, type_id: u32) {
        self.count_stats
            .lock()
            .unwrap()
            .rel
            .dirty_adj_types
            .insert(type_id);
    }

    /// Update one endpoint-side label count map for an incident relationship
    /// during a node label mutation (ADR-0739).
    pub(super) fn bump_side_label_counts(
        counts: &mut RelCounts,
        type_id: u32,
        is_out: bool,
        labels: &[u32],
        delta: CountDelta,
    ) {
        let side = if is_out {
            &mut counts.start_label_counts
        } else {
            &mut counts.end_label_counts
        };
        for &label in labels {
            let _ = Self::count_entry(side, &(type_id, label), delta, 0);
        }
    }

    /// Consistency-windowed check proving that `typed_adj_len` is exact and
    /// every reached endpoint of `type_ids` in `dir` carries all `req_labels`
    /// and (when `any_of_labels` is `Some`) at least one label in
    /// `any_of_labels` (ADR-0739). Returns `None` if `exact()` fails, any type
    /// has dirty adjacency, `dir` is `Both` with any live self-loop, or any
    /// type is non-homogeneous for the endpoint label requirement.
    pub(crate) fn windowed_homogeneity_proof(
        &self,
        exact: impl FnOnce() -> bool,
        dir: Direction,
        type_ids: &[u32],
        req_labels: &[u32],
        any_of_labels: Option<&[u32]>,
    ) -> Option<HomogeneityProof> {
        self.windowed_read(exact, |stats| {
            let mut has_self_loops = false;
            for &tid in type_ids {
                if stats.rel.dirty_adj_types.contains(&tid) {
                    return None;
                }
                if stats.rel.self_loop_counts.get(&tid).copied().unwrap_or(0) > 0 {
                    if matches!(dir, Direction::Both) {
                        // `typed_adj_len_ids(..., Both, ...)` sums `out + in`,
                        // double-counting self-loops compared to openCypher's
                        // single undirected traversal of a self-loop.
                        return None;
                    }
                    has_self_loops = true;
                }
                let total = stats.rel.rel_type_counts.get(&tid).copied().unwrap_or(0);
                if total > 0 && (!req_labels.is_empty() || any_of_labels.is_some()) {
                    let side_ok = |counts: &HashMap<(u32, u32), u64>, lid: u32| {
                        counts.get(&(tid, lid)).copied().unwrap_or(0) == total
                    };
                    let side_satisfies = |counts: &HashMap<(u32, u32), u64>| {
                        req_labels.iter().all(|&lid| side_ok(counts, lid))
                            && any_of_labels.is_none_or(|disjuncts| {
                                disjuncts.iter().any(|&lid| side_ok(counts, lid))
                            })
                    };
                    let ok = match dir {
                        Direction::Outgoing => side_satisfies(&stats.rel.end_label_counts),
                        Direction::Incoming => side_satisfies(&stats.rel.start_label_counts),
                        Direction::Both => {
                            side_satisfies(&stats.rel.end_label_counts)
                                && side_satisfies(&stats.rel.start_label_counts)
                        }
                    };
                    if !ok {
                        return None;
                    }
                }
            }
            Some(HomogeneityProof {
                has_self_loops,
                write_epoch: self.write_epoch_snapshot(),
            })
        })
    }

    /// Maximum distinct label sets scanned under the `count_stats` lock when
    /// proving endpoint-label disjointness, matching `CountStats`'s
    /// `LABEL_SET_FLOOR` so high-cardinality label combinations decline cleanly
    /// in `O(1)`.
    const ENDPOINT_DISJOINT_MAX_SETS: usize = 4096;

    /// Consistency-windowed proof that every `(src_i, dst_i, src_j, dst_j)`
    /// orientation pair in `required_disjoint_pairs` (indexing into `filters`)
    /// has disjoint source or disjoint target node populations on the live
    /// committed graph.
    ///
    /// Inspects every live distinct label set in `stats.label_set_counts`
    /// (including multi-label sets), so even a single live node carrying both
    /// endpoint label requirements causes the intersection check to fail
    /// soundly. Returns `None` if `exact()` fails (e.g. uncommitted scratch
    /// overlay, in-flight base write window, or older pinned snapshot) or if
    /// the distinct label-set count exceeds [`Self::ENDPOINT_DISJOINT_MAX_SETS`].
    pub(crate) fn windowed_endpoint_pairs_disjoint(
        &self,
        exact: impl FnOnce() -> bool,
        filters: &[EndpointLabelFilter],
        required_disjoint_pairs: &[(usize, usize, usize, usize)],
    ) -> Option<bool> {
        self.windowed_read(exact, |stats| {
            if stats.label_set_counts.len() > Self::ENDPOINT_DISJOINT_MAX_SETS {
                return None;
            }
            let disjoint = |a: &EndpointLabelFilter, b: &EndpointLabelFilter| -> bool {
                if matches!(a, EndpointLabelFilter::Empty)
                    || matches!(b, EndpointLabelFilter::Empty)
                {
                    return true;
                }
                !stats
                    .label_set_counts
                    .iter()
                    .any(|(set, &count)| count > 0 && a.matches(set) && b.matches(set))
            };
            let all_disjoint = required_disjoint_pairs.iter().all(|&(si, di, sj, dj)| {
                disjoint(&filters[si], &filters[sj]) || disjoint(&filters[di], &filters[dj])
            });
            Some(all_disjoint)
        })
    }
}
