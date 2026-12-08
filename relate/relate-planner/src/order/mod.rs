//! Cardinality estimates and MATCH pattern order.
//!
//! A missing count falls back to a rank sentinel. Measured counts may be
//! scaled by relationship degree; rank sentinels stay unscaled.

use std::cmp::Reverse;
use std::collections::HashSet;

use relate_ir::{Direction, Expr, NodePattern, PathPattern, RelPattern};
use relate_names::NamedToken;

use crate::stats::{DegreeDir, DirectionalDegreeStats, NoPatternStats, PatternStats, TwoHopShape};

#[cfg(test)]
mod degree_stats_tests;
mod estimate;
#[cfg(test)]
mod estimator_matrix_tests;
mod junction;
mod reverse;
mod selectivity;
mod strategy;
#[cfg(test)]
mod strategy_tests;
mod wcoj;
mod wcoj_cost;
#[cfg(test)]
mod wcoj_tests;

pub use estimate::{
    best_seek, crossover_scan_rows, endpoint_estimate, plain_limit_declines_mixed_union,
    plan_value_buckets, range_seek_gated, where_conjuncts_of, Basis, Bound, Estimate, SeekPick,
};
use estimate::{endpoint_bound, label_hits, RANK_BARE};
pub use junction::{
    can_reverse_varlen_leg, detect_junction_split, junction_legs_have_cross_inline_refs,
    reverse_varlen_leg, split_junction_legs, JunctionSplitPoint,
};
pub use reverse::{can_reverse_path, reverse_path};
use reverse::{element_hops, has_reversible_quantified_elements, path_endpoints, reversal_safe};
pub use selectivity::SelectivityBucket;
pub(crate) use strategy::plan_match_strategies;
pub use strategy::{
    evaluate_cross_clause_cost, CrossClauseCost, CrossClauseSearchEnd, MatchStrategy,
    HASH_JOIN_MIN_SIDE_ROWS,
};
pub use wcoj::{
    collect_fused_wcoj_run, plan_wcoj, plan_wcoj_fused, FusedWcojRun, WcojBackEdge, WcojEdgeRef,
    WcojPlan, WcojVertexPlan,
};

/// Total-ordered `f64` wrapper using `f64::total_cmp` for deterministic,
/// panic-free tuple comparisons shared across pattern orientation and WCOJ
/// cost ordering.
#[derive(Clone, Copy, Debug)]
pub(super) struct OrderedF64(pub(super) f64);

impl PartialEq for OrderedF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Direction of a hop traversal as seen from the vertex being expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TraversalDir {
    Out,
    In,
    Both,
}

impl TraversalDir {
    /// Derive the traversal direction from a written `RelPattern` and
    /// `seed_is_start` (from [`seed_on_rel_start`]).
    pub(super) fn from_hop(rel: &RelPattern, seed_is_start: bool) -> Self {
        match rel.direction {
            Direction::Both => Self::Both,
            Direction::Outgoing | Direction::Incoming => {
                if seed_is_start {
                    Self::Out
                } else {
                    Self::In
                }
            }
        }
    }

    /// Convert a `Direction` already oriented away from a bound vertex.
    pub(super) fn from_direction(dir: Direction) -> Self {
        match dir {
            Direction::Outgoing => Self::Out,
            Direction::Incoming => Self::In,
            Direction::Both => Self::Both,
        }
    }

    /// Flip direction when viewing the same edge from its opposite endpoint.
    pub(super) fn flip(self) -> Self {
        match self {
            Self::Out => Self::In,
            Self::In => Self::Out,
            Self::Both => Self::Both,
        }
    }
}

/// Direction-aware hop cardinality and skew summary from
/// [`PatternStats::directional_degree_stats`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HopExtension {
    /// Expected fanout per bound-label row (`edges / label_rows`, or clamped
    /// to `<= 1.0` via [`DirectionalDegreeStats::rate_unique`] when a unique
    /// key applies).
    pub rate: f64,
    /// Estimated output rows for the given input row count.
    pub rows: u128,
    /// Skew / uncertainty ratio `max_degree / avg_degree`, floored at `1.0`.
    pub uncertainty: f64,
    /// Size-biased (second-moment) expected degree `∑ d^2 / edges`.
    pub size_biased_degree: f64,
}

/// Canonical lookup of [`DirectionalDegreeStats`] for a node's label set,
/// single relationship type, and traversal direction. For multiple labels on
/// the node, picks the tightest (minimum-rate) bound, mirroring `label_hits`
/// and `degree_tail`.
pub(super) fn directional_stats_for_labels(
    labels: &[NamedToken],
    rel_type: &NamedToken,
    dir: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<DirectionalDegreeStats> {
    labels
        .iter()
        .filter_map(|label| match dir {
            TraversalDir::Out => stats.directional_degree_stats(label, rel_type, DegreeDir::Out),
            TraversalDir::In => stats.directional_degree_stats(label, rel_type, DegreeDir::In),
            TraversalDir::Both => {
                let out = stats.directional_degree_stats(label, rel_type, DegreeDir::Out)?;
                let inbound = stats.directional_degree_stats(label, rel_type, DegreeDir::In)?;
                Some(DirectionalDegreeStats {
                    edges: out.edges.saturating_add(inbound.edges),
                    label_rows: out.label_rows.max(inbound.label_rows),
                    max_degree: out.max_degree.saturating_add(inbound.max_degree),
                    tail: out.tail.saturating_add(inbound.tail),
                    sum_sq: out.sum_sq.saturating_add(inbound.sum_sq),
                })
            }
        })
        .min_by(|a, b| a.rate().total_cmp(&b.rate()))
}

fn two_hop_for_single_label(
    mid_label: Option<&NamedToken>,
    t1: &NamedToken,
    dir1_at_mid: TraversalDir,
    t2: &NamedToken,
    dir2_at_mid: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<u128> {
    let ask = |shape, a, b| stats.two_hop_count(shape, mid_label, a, b);
    match (dir1_at_mid, dir2_at_mid) {
        // ()-[:t1]->(m)-[:t2]->()
        (TraversalDir::In, TraversalDir::Out) => ask(TwoHopShape::InOut, t1, t2),
        // ()<-[:t1]-(m)<-[:t2]-() == ()-[:t2]->(m)-[:t1]->()
        (TraversalDir::Out, TraversalDir::In) => ask(TwoHopShape::InOut, t2, t1),
        // ()<-[:t1]-(m)-[:t2]->()
        (TraversalDir::Out, TraversalDir::Out) => ask(TwoHopShape::OutOut, t1, t2),
        // ()-[:t1]->(m)<-[:t2]-()
        (TraversalDir::In, TraversalDir::In) => ask(TwoHopShape::InIn, t1, t2),
        (TraversalDir::Both, TraversalDir::Out) => {
            Some(ask(TwoHopShape::InOut, t1, t2)?.saturating_add(ask(TwoHopShape::OutOut, t1, t2)?))
        }
        (TraversalDir::Both, TraversalDir::In) => {
            Some(ask(TwoHopShape::InIn, t1, t2)?.saturating_add(ask(TwoHopShape::InOut, t2, t1)?))
        }
        (TraversalDir::Out, TraversalDir::Both) => {
            Some(ask(TwoHopShape::OutOut, t1, t2)?.saturating_add(ask(TwoHopShape::InOut, t2, t1)?))
        }
        (TraversalDir::In, TraversalDir::Both) => {
            Some(ask(TwoHopShape::InOut, t1, t2)?.saturating_add(ask(TwoHopShape::InIn, t1, t2)?))
        }
        (TraversalDir::Both, TraversalDir::Both) => Some(
            ask(TwoHopShape::InOut, t1, t2)?
                .saturating_add(ask(TwoHopShape::InOut, t2, t1)?)
                .saturating_add(ask(TwoHopShape::OutOut, t1, t2)?)
                .saturating_add(ask(TwoHopShape::InIn, t1, t2)?),
        ),
    }
}

/// Conditional Markov-2 fanout of traversing `(t2, dir2_at_mid)` out of a
/// middle vertex `m` that was reached via `(t1, dir1_at_mid)`, where both
/// directions are oriented as seen from `m`.
///
/// Returns `two_hop_count(shape, mid_label, t1, t2) / edges(m, t1, dir1_at_mid)`,
/// or `None` when the two-hop table or edge denominator is unavailable.
pub(super) fn conditional_two_hop_fanout(
    mid_labels: &[NamedToken],
    t1: &NamedToken,
    dir1_at_mid: TraversalDir,
    t2: &NamedToken,
    dir2_at_mid: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<f64> {
    let thc = if mid_labels.is_empty() {
        two_hop_for_single_label(None, t1, dir1_at_mid, t2, dir2_at_mid, stats)?
    } else {
        mid_labels
            .iter()
            .filter_map(|l| {
                two_hop_for_single_label(Some(l), t1, dir1_at_mid, t2, dir2_at_mid, stats)
            })
            .min()?
    };

    let prev_edges = if !mid_labels.is_empty() {
        directional_stats_for_labels(mid_labels, t1, dir1_at_mid, stats)
            .map(|d| u128::from(d.edges))
    } else {
        None
    }
    .or_else(|| {
        let total = u128::from(stats.rel_type_rows(t1)?);
        Some(match dir1_at_mid {
            TraversalDir::Both => total.saturating_mul(2),
            TraversalDir::Out | TraversalDir::In => total,
        })
    })?;

    if prev_edges == 0 {
        return (thc == 0).then_some(0.0);
    }
    let cond = thc as f64 / prev_edges as f64;
    (cond.is_finite() && cond >= 0.0).then_some(cond)
}

fn scale_rate(rows: u128, rate: f64, edge_cap: Option<u64>, hop_rows: HopRows) -> u128 {
    if rows == 0 || rate <= 0.0 || !rate.is_finite() {
        return 0;
    }
    let raw = (rows as f64) * rate;
    let rounded = if raw >= u128::MAX as f64 {
        u128::MAX
    } else {
        raw.round() as u128
    };
    let nonzero = rounded.max(1);
    match (hop_rows, edge_cap) {
        (HopRows::Seeds, Some(cap)) => nonzero.min(u128::from(cap)),
        _ => nonzero,
    }
}

/// Direction-aware hop extension summary (`rate`, scaled `rows`, `uncertainty`,
/// and `size_biased_degree`) when [`PatternStats::directional_degree_stats`]
/// can price the hop. When `unique_key` is `true`, clamps the rate to `<= 1.0`
/// via [`DirectionalDegreeStats::rate_unique`].
pub fn hop_extension(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    unique_key: bool,
    stats: &dyn PatternStats,
) -> Option<HopExtension> {
    let RelTypes::One(rel_type) = RelTypes::of(rel) else {
        return None;
    };
    let dir = TraversalDir::from_hop(rel, seed_is_start);
    let dstats = directional_stats_for_labels(&start.labels, rel_type, dir, stats)?;
    let rate = if unique_key {
        dstats.rate_unique()
    } else {
        dstats.rate()
    };
    let scaled = scale_rate(rows, rate, Some(dstats.edges), HopRows::Seeds);
    Some(HopExtension {
        rate,
        rows: scaled,
        uncertainty: dstats.uncertainty(),
        size_biased_degree: dstats.size_biased_degree(),
    })
}

/// One orientation's price: the degree-scaled walk cost, the seed's own
/// row estimate, the basis that estimate carries, and the peak hop degree
/// skew (`uncertainty >= 1.0`) — the tie-breaks need the seed side and
/// skew, so they are returned rather than recomputed (stellar F-2-6).
#[derive(Clone, Copy)]
struct DirectionCost {
    work: u128,
    walked: u128,
    seed: u128,
    basis: Basis,
    uncertainty: OrderedF64,
}

fn walk_uncertainty<'a>(
    hops: impl Iterator<Item = Hop<'a>>,
    stats: &dyn PatternStats,
) -> OrderedF64 {
    let mut peak = 1.0_f64;
    for (node, rel, seed_is_start) in hops {
        if let RelTypes::One(rel_type) = RelTypes::of(rel) {
            let dir = TraversalDir::from_hop(rel, seed_is_start);
            if let Some(dstats) = directional_stats_for_labels(&node.labels, rel_type, dir, stats) {
                peak = peak.max(dstats.uncertainty());
            }
        }
    }
    OrderedF64(peak)
}

/// The price of walking `path` in one direction.
fn direction_cost(
    path: &PathPattern,
    reversed: bool,
    bound: Bound<'_>,
    where_conjuncts: &[&Expr],
    stats: &dyn PatternStats,
) -> DirectionCost {
    if path.nodes.is_empty() {
        if !has_reversible_quantified_elements(path) {
            return DirectionCost {
                work: RANK_BARE,
                walked: RANK_BARE,
                seed: RANK_BARE,
                basis: Basis::Rank,
                uncertainty: OrderedF64(1.0),
            };
        }
        let Some((first, last)) = path_endpoints(path) else {
            return DirectionCost {
                work: RANK_BARE,
                walked: RANK_BARE,
                seed: RANK_BARE,
                basis: Basis::Rank,
                uncertainty: OrderedF64(1.0),
            };
        };
        let seed = if reversed { last } else { first };
        let estimate = endpoint_estimate(seed, bound, where_conjuncts.iter().copied(), stats);
        let hops = element_hops(path, reversed);
        let walked = walk_cost(estimate, hops.into_iter(), stats);
        return DirectionCost {
            work: walked,
            walked,
            seed: seed_rows(estimate),
            basis: estimate.basis(),
            uncertainty: walk_uncertainty(hops.into_iter(), stats),
        };
    }
    // The walk cost and the tie-break seed both read the one shared
    // spellings — [`walk_cost`] and [`seed_rows`] — the same arithmetic
    // the executor's estimate runs (LABS-671). The oriented view is two
    // iterator directions, never the collected `Vec` pair this used to
    // build per call: the seed endpoint is the walk's first node in the
    // walked direction, the hop chain zips nodes with rels in it, and
    // the orientation fact is derived beside both.
    let (seed, dest) = if reversed {
        (
            path.nodes.last().expect("nodes is non-empty"),
            path.nodes.first().expect("nodes is non-empty"),
        )
    } else {
        (
            path.nodes.first().expect("nodes is non-empty"),
            path.nodes.last().expect("nodes is non-empty"),
        )
    };
    let estimate = endpoint_estimate(seed, bound, where_conjuncts.iter().copied(), stats);
    let end_bound = endpoint_bound(dest, bound);
    let (work, walked, uncertainty) = if reversed {
        let hops = || {
            path.nodes
                .iter()
                .rev()
                .zip(path.rels.iter().rev())
                .map(|(node, rel)| (node, rel, seed_on_rel_start(rel, true)))
        };
        let walked = walk_cost(estimate, hops(), stats);
        let work = if path.rels.len() >= 2 {
            walk_work(estimate, hops(), path.rels.len(), end_bound, stats)
        } else {
            walked
        };
        (work, walked, walk_uncertainty(hops(), stats))
    } else {
        let hops = || {
            path.nodes
                .iter()
                .zip(path.rels.iter())
                .map(|(node, rel)| (node, rel, seed_on_rel_start(rel, false)))
        };
        let walked = walk_cost(estimate, hops(), stats);
        let work = if path.rels.len() >= 2 {
            walk_work(estimate, hops(), path.rels.len(), end_bound, stats)
        } else {
            walked
        };
        (work, walked, walk_uncertainty(hops(), stats))
    };
    DirectionCost {
        work,
        walked,
        seed: seed_rows(estimate),
        basis: estimate.basis(),
        uncertainty,
    }
}

/// Which side of `rel` a walk's seed node rides (LABS-426): the typed
/// derivation every walk-orientation consumer shares — a written-outgoing
/// rel seeded from its start side walked forward, a written-incoming one
/// seeded from its start side walked reversed, and an UNDIRECTED rel has
/// no start side in either orientation (the mean stays; the histogram is
/// keyed by the start side only). [`reverse_path`] flips directions, so a
/// post-reversal spelling is its own written direction.
pub fn seed_on_rel_start(rel: &RelPattern, reversed: bool) -> bool {
    match rel.direction {
        relate_ir::Direction::Outgoing => !reversed,
        relate_ir::Direction::Incoming => reversed,
        relate_ir::Direction::Both => false,
    }
}

/// What one hop's input rows are — the fact that decides whether the
/// degree-sum clamp holds ([`apply_degree`] vs [`apply_path_degree`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HopRows {
    /// Distinct seed nodes: their degree sum cannot exceed the rel
    /// type's total, so the tail estimate clamps at it.
    Seeds,
    /// Paths: one node recurs across many rows (every path through it),
    /// so the distinct-seed sum bound does not hold and the tail
    /// multiplies unclamped.
    Paths,
}

/// One hop's fanout over a distinct seed set — the planner's walk model
/// and the kernels' cost gates price a hop leaving distinct nodes with
/// it (see [`HopRows::Seeds`]).
pub fn apply_degree(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
) -> u128 {
    scale_degree(rows, start, rel, seed_is_start, stats, HopRows::Seeds)
}

/// One hop's fanout over a path multiset — [`apply_degree`]'s policy
/// without its degree-sum clamp ([`HopRows::Paths`]): a chained path
/// multiplicity (a quantifier's second and later hops) whose rows are
/// paths, not distinct nodes. `pub` for the frontier family's cost gate,
/// which prices the DFS's path count against the distinct endpoints.
pub fn apply_path_degree(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
) -> u128 {
    scale_degree(rows, start, rel, seed_is_start, stats, HopRows::Paths)
}

fn scale_degree(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
    hop_rows: HopRows,
) -> u128 {
    priced_degree(rows, start, rel, seed_is_start, stats, hop_rows).unwrap_or(rows)
}

/// How many relationship types a hop names: the one discriminator the
/// hop-pricing sites share, so the "exactly one type" test cannot drift
/// between them.
enum RelTypes<'a> {
    /// An untyped rel.
    None,
    /// Exactly one named type.
    One(&'a NamedToken),
    /// An alternation (`[:A|B]`).
    Many,
}

impl<'a> RelTypes<'a> {
    fn of(rel: &'a RelPattern) -> Self {
        match rel.types.as_slice() {
            [] => Self::None,
            [one] => Self::One(one),
            _ => Self::Many,
        }
    }
}

/// One hop's fanout for a kernel's cost gate (LABS-991): [`apply_degree`]'s
/// price where the statistics can name one, and — where they cannot (an
/// untyped rel, or a hop leaving an unlabeled node, which the walk model
/// leaves at the input row count) — the out-degree tail over every
/// labeled node ([`PatternStats::any_degree_tail`]), unclamped so the
/// bound compounds across a chain's hops. A hop leaving the walk's seed on
/// the rel's start side only: the in-degree and undirected shapes have no
/// histogram to ride and keep the unpriced row count, as does a stats
/// source with no histogram. `pub` for the executor kernels' gate, the one
/// consumer — the planner's own orientation costs keep [`apply_degree`].
pub fn apply_hop_bound(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
) -> u128 {
    if let Some(priced) = priced_degree(rows, start, rel, seed_is_start, stats, HopRows::Seeds) {
        return priced;
    }
    if !seed_is_start {
        return rows;
    }
    // One named type rides that type's tail; untyped and alternated
    // (`[:A|B]`) rels ride the any-type tail, which bounds every type.
    let rel_type = match RelTypes::of(rel) {
        RelTypes::One((rel_type, _)) => Some(rel_type),
        RelTypes::None | RelTypes::Many => None,
    };
    stats
        .any_degree_tail(rel_type)
        .map_or(rows, |tail| rows.saturating_mul(u128::from(tail)))
}

/// The walk model's price for one hop, or `None` when the statistics
/// cannot name one (an untyped or alternated rel, no rel-type count, a
/// seed with no label count or an empty label) — the callers differ only
/// in what an unpriced hop costs.
fn priced_degree(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
    hop_rows: HopRows,
) -> Option<u128> {
    let RelTypes::One(rel_type) = RelTypes::of(rel) else {
        return None;
    };
    // REL8-2353: prefer exact direction-aware degree stats when available
    // (`rate = edges / label_rows` with zero-degree nodes in the denominator).
    let dir = TraversalDir::from_hop(rel, seed_is_start);
    if let Some(dstats) = directional_stats_for_labels(&start.labels, rel_type, dir, stats) {
        if dstats.label_rows == 0 || dstats.edges == 0 {
            return Some(0);
        }
        return Some(scale_rate(
            rows,
            dstats.rate(),
            (hop_rows == HopRows::Seeds).then_some(dstats.edges),
            hop_rows,
        ));
    }
    // LABS-426 (the mean-to-tail flip): fallback for stats sources that carry
    // an out-degree histogram tail without `DirectionalDegreeStats`.
    if seed_is_start {
        if let Some(tail) = start
            .labels
            .iter()
            .filter_map(|label| stats.degree_tail(label, rel_type))
            .min()
        {
            let scaled = rows.saturating_mul(u128::from(tail));
            return Some(match (hop_rows, stats.rel_type_rows(rel_type)) {
                (HopRows::Seeds, Some(total)) => scaled.min(u128::from(total)),
                _ => scaled,
            });
        }
    }
    let rel_rows = stats.rel_type_rows(rel_type)?;
    let label_rows = label_hits(start, stats)?;
    if label_rows == 0 {
        return None;
    }
    let scaled = rows.saturating_mul(u128::from(rel_rows)) / u128::from(label_rows);
    Some(if rows > 0 && rel_rows > 0 && scaled == 0 {
        1
    } else {
        scaled
    })
}

pub fn seed_rows(estimate: Estimate) -> u128 {
    // The seed's own cost IS the zero-hop walk — one spelling, derived
    // from [`walk_cost`] (the compound model's own doc). Stats is never
    // read on an empty chain, so the no-stats placeholder serves.
    walk_cost(estimate, std::iter::empty::<Hop<'_>>(), &NoPatternStats)
}

/// One hop of the walk model's input: the node the walk is leaving,
/// the rel it traverses, and the hop's derived orientation fact
/// (`seed_is_start`, from the one typed derivation
/// [`seed_on_rel_start`]) — computed once by the orientation owner,
/// never re-derived inside the walk.
pub type Hop<'a> = (&'a NodePattern, &'a RelPattern, bool);

/// The degree-scaled walk over `hops`: one spelling of hop
/// application, read by every walk cost via [`walk_cost`] (module-
/// private: its only callers are in this module).
///
/// For consecutive typed hops `(prev_rel) -> (mid) -> (rel)`, uses the exact
/// Markov-2 conditional rate from [`PatternStats::two_hop_count`] when
/// available, falling back cleanly to 1-hop [`apply_degree`] when `None`.
/// Fixed-point multiplier for [`walk_work`] so bound-endpoint seeds (`rows = 1`)
/// preserve sub-unit degree ratios (`rel_rows / node_count`) instead of
/// truncating every low-density hop to `1`.
const WORK_SCALE: u128 = 1_000;

/// Single hop-scaling core shared by [`degree_walk`] (final output cardinality)
/// and [`walk_work`] (cumulative intermediate work for orientation choice).
fn walk_hops<'a>(
    rows: u128,
    hops: impl Iterator<Item = Hop<'a>>,
    hop_count: Option<usize>,
    end_bound: bool,
    stats: &dyn PatternStats,
) -> (u128, u128) {
    let mut output = rows;
    let mut work = rows;
    let mut prev: Option<(&RelPattern, TraversalDir)> = None;
    for (idx, (node, rel, seed_is_start)) in hops.enumerate() {
        // When the final endpoint of a multi-hop walk is already bound, the
        // closing hop is an `ExpandInto` probe against that bound node, not an
        // unconstrained fanout: charge the rows entering the probe and stop.
        if end_bound && hop_count.is_some_and(|n| idx + 1 == n) {
            work = work.saturating_add(output);
            break;
        }
        let cur_dir = TraversalDir::from_hop(rel, seed_is_start);
        let two_hop_scaled = prev.and_then(|(prev_rel, prev_dir)| {
            let (RelTypes::One(t1), RelTypes::One(t2)) =
                (RelTypes::of(prev_rel), RelTypes::of(rel))
            else {
                return None;
            };
            let cond =
                conditional_two_hop_fanout(&node.labels, t1, prev_dir.flip(), t2, cur_dir, stats)?;
            Some(scale_rate(output, cond, None, HopRows::Paths))
        });
        output = two_hop_scaled.unwrap_or_else(|| {
            if prev.is_some() {
                apply_path_degree(output, node, rel, seed_is_start, stats)
            } else {
                let stepped = apply_degree(output, node, rel, seed_is_start, stats);
                // Inside orientation work scoring (`hop_count.is_some()`), an
                // unlabeled bound seed (e.g. `(f)` inside `EXISTS { MATCH (f)-[:R]->... }`)
                // has no label-scoped degree stat; if `any_degree_tail` is also
                // absent, fall back to the rel type's total row count so a sparse
                // rel type (`hasModerator`) still beats a dense one (`hasMember`).
                if hop_count.is_some() && stepped == output && node.labels.is_empty() {
                    if let RelTypes::One(rel_type) = RelTypes::of(rel) {
                        if let Some(rel_rows) = stats.rel_type_rows(rel_type) {
                            return output.saturating_mul(u128::from(rel_rows).max(1));
                        }
                    }
                }
                stepped
            }
        });
        work = work.saturating_add(output);
        prev = Some((rel, cur_dir));
    }
    (output, work)
}

fn degree_walk<'a>(
    rows: u128,
    hops: impl Iterator<Item = Hop<'a>>,
    stats: &dyn PatternStats,
) -> u128 {
    walk_hops(rows, hops, None, false, stats).0
}

fn walk_work<'a>(
    estimate: Estimate,
    hops: impl Iterator<Item = Hop<'a>>,
    hop_count: usize,
    end_bound: bool,
    stats: &dyn PatternStats,
) -> u128 {
    match estimate {
        Estimate::Measured(rows) => {
            let scaled = rows.saturating_mul(WORK_SCALE);
            walk_hops(scaled, hops, Some(hop_count), end_bound, stats)
                .1
                .max(scaled)
        }
        Estimate::Scanned { rows, scan, .. } => {
            let scaled = rows.saturating_mul(WORK_SCALE);
            walk_hops(scaled, hops, Some(hop_count), end_bound, stats)
                .1
                .max(scan.saturating_mul(WORK_SCALE))
        }
        Estimate::Rank(rows) => rows,
    }
}

/// The walk cost of an endpoint estimate over `hops` — the ONE model
/// of which estimate kind gets which walk, read by the planner's
/// `direction_cost` (the whole pattern's hop chain) and the executor's
/// `GraphStats::estimate` (the first hop of the same chain), so the
/// per-row start selection and the plan-time orientation cannot
/// disagree on the anchor (LABS-671's insurance test ties them at the
/// executor side). A measured seed walks the degree-scaled chain; a
/// sampled `CONTAINS` seed compounds (ADR-0474): its walk cost is the
/// degree-scaled output floored at the whole-label scan — the scan is
/// paid once, before any hop, so it never rides the degree (GBL SF0.1
/// q8: the 13,750-row Forum scan floor keeps the 137-row sampled title
/// seed from undercutting Person's 1,528-row scan whose degree-scaled
/// walk lands on the same 13,750 rels). A rank sentinel carries no
/// measured label to scale — its rows travel unscaled.
pub fn walk_cost<'a>(
    estimate: Estimate,
    hops: impl Iterator<Item = Hop<'a>>,
    stats: &dyn PatternStats,
) -> u128 {
    match estimate {
        // The seed scan (or seek) is paid once before any hop expands, so a
        // sparse outgoing rel type (e.g. 142 edges over 450k nodes) cannot
        // undercut the scan cost of visiting all seed nodes.
        Estimate::Measured(rows) => degree_walk(rows, hops, stats).max(rows),
        // the compound: the degree-scaled walk floored at the scan
        Estimate::Scanned { rows, scan, .. } => degree_walk(rows, hops, stats).max(scan),
        Estimate::Rank(rows) => rows,
    }
}

/// `(reversed, cost)`. A strictly cheaper expanded cost wins. When both
/// directions estimate the same output (a typed hop scaled by its degree),
/// the smaller seed endpoint wins (ADR-0218): that is the scan, and the
/// expanded row count hides it. Equal seeds go to the more trustworthy
/// seed basis; equal bases keep the written direction.
fn choose_orientation(
    path: &PathPattern,
    bound: Bound<'_>,
    where_conjuncts: &[&Expr],
    stats: &dyn PatternStats,
) -> (bool, u128) {
    // The written orientation is the one the elements' left-to-right
    // binding order is defined on; a locked or peer-referenced path keeps
    // it. Beyond that, an orientation is forced exactly when only one
    // endpoint is bound — seed from the bound end.
    let forced = match path_endpoints(path) {
        Some((first, last)) if can_reverse_path(path, bound) => {
            let first_bound = endpoint_bound(first, bound);
            let last_bound = endpoint_bound(last, bound);
            if first_bound && !last_bound {
                Some(false)
            } else if last_bound && !first_bound {
                Some(true)
            } else {
                None
            }
        }
        _ => Some(false),
    };
    if let Some(reversed) = forced {
        return (
            reversed,
            direction_cost(path, reversed, bound, where_conjuncts, stats).walked,
        );
    }
    let written = direction_cost(path, false, bound, where_conjuncts, stats);
    let flipped = direction_cost(path, true, bound, where_conjuncts, stats);
    // A strictly cheaper cost wins, then the smaller seed; a tie on both
    // goes to the seed whose estimate is the more trustworthy (a
    // statistic over a default table); a tie on basis prefers the less
    // skewed hop distribution (lower uncertainty). Equal everything keeps
    // the written direction.
    let flip = (
        flipped.work,
        flipped.walked,
        flipped.seed,
        Reverse(flipped.basis),
        flipped.uncertainty,
    ) < (
        written.work,
        written.walked,
        written.seed,
        Reverse(written.basis),
        written.uncertainty,
    );
    if flip {
        (true, flipped.walked)
    } else {
        (false, written.walked)
    }
}

fn pattern_touches(path: &PathPattern, bound: Bound<'_>) -> bool {
    relate_ir::path_pattern_vars(path).any(|var| var.with_str(|text| bound(text)))
}

/// Greedy seed plus connected expansion: the cheapest pattern seeds, then
/// each next pattern that shares a variable already bound (LABS-157), or
/// the cheapest remaining one when none is connected. Orientation and the
/// bound set advance with every chosen pattern; the grown set stays
/// internal (connectivity/orientation state — the caller's binding set is
/// `rewrite.rs`'s `advance_bound` fold, the one spelling of what a clause
/// binds). Equal costs keep written order.
pub(crate) fn order_patterns(
    patterns: &mut Vec<PathPattern>,
    prebound: &HashSet<String>,
    where_clause: Option<&Expr>,
    stats: &dyn PatternStats,
) {
    let mut bound = prebound.clone();
    // The MATCH's conjunct view, derived once for every orientation this
    // MATCH prices: the where clause is loop-invariant, so each
    // candidate's `choose_orientation` reads this slice instead of
    // re-flattening the `AND` tree per call.
    let where_conjuncts = where_conjuncts_of(where_clause);
    let mut pending: Vec<(usize, PathPattern)> =
        std::mem::take(patterns).into_iter().enumerate().collect();
    let mut chosen = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        // The bound set stays the loop's mutable state; the ladder reads
        // it through the membership predicate (one view per iteration,
        // re-created after each chosen pattern extends the set).
        let bound_view = |name: &str| bound.contains(name);
        // The greedy candidate rule without the collected index `Vec`s
        // this used to build per iteration: when a pattern is already
        // chosen and some pending pattern connects to the bound set, the
        // connected patterns are the candidates, otherwise every pending
        // pattern is (the first choice is unmade or nothing connects).
        let connected_exists = !chosen.is_empty()
            && pending
                .iter()
                .any(|(_, path)| pattern_touches(path, &bound_view));
        // The first (cost, written) minimum wins — `min_by_key` settles
        // it over the filtered candidates without collecting them.
        let (index, (reversed, _)) = pending
            .iter()
            .enumerate()
            .filter(|(_, (_, path))| !connected_exists || pattern_touches(path, &bound_view))
            .map(|(index, (_, path))| {
                (
                    index,
                    choose_orientation(path, &bound_view, &where_conjuncts, stats),
                )
            })
            .min_by_key(|&(index, (_, cost))| (cost, pending[index].0))
            .expect("candidate set is non-empty");
        let (_, mut path) = pending.remove(index);
        if reversed {
            reverse_path(&mut path);
        }
        add_pattern_vars(&mut bound, &path);
        chosen.push(path);
    }
    *patterns = chosen;
}

/// Add one pattern's variables to a binding set — the ordering pass's own
/// incremental scope, fed pattern by pattern as `order_patterns` commits
/// each chosen orientation. The canonical IR walk supplies the names for
/// both pattern representations.
fn add_pattern_vars(bound: &mut HashSet<String>, p: &PathPattern) {
    // Map-bridge feeds: the bound sets stay String-keyed; every IR name
    // renders once, at its push.
    bound.extend(
        relate_ir::pattern_anchor_variables(p)
            .into_iter()
            .map(|name| name.to_string()),
    );
}

#[cfg(test)]
mod tests;
