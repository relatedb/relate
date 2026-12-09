//! Hop-degree and multi-hop walk cost pricing for pattern ordering.

use relate_ir::{NodePattern, RelPattern};
use relate_names::NamedToken;

use crate::stats::{NoPatternStats, PatternStats};

use super::estimate::{label_hits, Estimate};
use super::{conditional_two_hop_fanout, directional_stats_for_labels, TraversalDir};

/// What one hop's input rows are — the fact that decides whether the
/// degree-sum clamp holds ([`apply_degree`] vs [`apply_path_degree`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HopRows {
    /// Distinct seed nodes: their degree sum cannot exceed the rel
    /// type's total, so the tail estimate clamps at it.
    Seeds,
    /// Paths: one node recurs across many rows (every path through it),
    /// so the distinct-seed sum bound does not hold and the tail
    /// multiplies unclamped.
    Paths,
}

/// How many relationship types a hop names: the one discriminator the
/// hop-pricing sites share, so the "exactly one type" test cannot drift
/// between them.
pub(super) enum RelTypes<'a> {
    /// An untyped rel.
    None,
    /// Exactly one named type.
    One(&'a NamedToken),
    /// An alternation (`[:A|B]`).
    Many,
}

impl<'a> RelTypes<'a> {
    pub(super) fn of(rel: &'a RelPattern) -> Self {
        match rel.types.as_slice() {
            [] => Self::None,
            [one] => Self::One(one),
            _ => Self::Many,
        }
    }
}

pub(super) fn scale_rate(rows: u128, rate: f64, edge_cap: Option<u64>, hop_rows: HopRows) -> u128 {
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
/// cannot name one (an untyped rel, no rel-type count, a seed with no
/// label count or an empty label) — the callers differ only in what an
/// unpriced hop costs. For an alternated rel (`[:A|B]`), sums the
/// per-type directional prices across all priced types.
fn priced_degree(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
    hop_rows: HopRows,
) -> Option<u128> {
    match RelTypes::of(rel) {
        RelTypes::None => None,
        RelTypes::One(rel_type) => {
            priced_degree_for_type(rows, start, rel, rel_type, seed_is_start, stats, hop_rows)
        }
        RelTypes::Many => {
            let mut total: u128 = 0;
            let mut any_priced = false;
            for rel_type in &rel.types {
                if let Some(priced) = priced_degree_for_type(
                    rows,
                    start,
                    rel,
                    rel_type,
                    seed_is_start,
                    stats,
                    hop_rows,
                ) {
                    total = total.saturating_add(priced);
                    any_priced = true;
                }
            }
            any_priced.then_some(total)
        }
    }
}

fn priced_degree_for_type(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    rel_type: &NamedToken,
    seed_is_start: bool,
    stats: &dyn PatternStats,
    hop_rows: HopRows,
) -> Option<u128> {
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
/// [`super::seed_on_rel_start`]) — computed once by the orientation owner,
/// never re-derived inside the walk.
pub type Hop<'a> = (&'a NodePattern, &'a RelPattern, bool);

/// Fixed-point multiplier for [`walk_work`] so bound-endpoint seeds (`rows = 1`)
/// preserve sub-unit degree ratios (`rel_rows / node_count`) instead of
/// truncating every low-density hop to `1`.
const WORK_SCALE: u128 = 1_000;

/// Default hop depth assumed when pricing an unbounded variable-length
/// relationship (`*0..`, `*1..`, `*`) in [`walk_hops`].
const UNBOUNDED_VARLEN_COST_HOPS: u32 = 4;

/// Upper cap on compounded hops in [`walk_hops`] so wide bounded ranges
/// (`*1..100`) stay informative without saturating to `u128::MAX`.
const MAX_VARLEN_COST_HOPS: u32 = 6;

/// Multi-hop fan-out estimate for a variable-length relationship (`*min..max`
/// or unbounded `*0..` / `*1..`), compounding [`apply_degree`] /
/// [`apply_path_degree`] across up to [`MAX_VARLEN_COST_HOPS`] depths and
/// clamping each compounded frontier by the sum of listed rel-type counts.
fn step_var_length(
    output: u128,
    node: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    stats: &dyn PatternStats,
) -> u128 {
    let min_h = rel.min_hops;
    let max_h = rel
        .max_hops
        .unwrap_or(UNBOUNDED_VARLEN_COST_HOPS)
        .min(MAX_VARLEN_COST_HOPS);
    if max_h == 0 {
        return output;
    }
    let per_hop_cap: Option<u128> = if rel.types.is_empty() {
        None
    } else {
        rel.types.iter().try_fold(0_u128, |acc, rel_type| {
            stats
                .rel_type_rows(rel_type)
                .map(|n| acc.saturating_add(u128::from(n)))
        })
    };
    let mut total = if min_h == 0 { output } else { 0 };
    let mut frontier = apply_degree(output, node, rel, seed_is_start, stats);
    if min_h <= 1 {
        total = total.saturating_add(frontier);
    }
    for h in 2..=max_h {
        if frontier == 0 {
            break;
        }
        let next = apply_path_degree(frontier, node, rel, seed_is_start, stats);
        frontier = match per_hop_cap {
            Some(cap) => next.min(cap.max(output)),
            None => next,
        };
        if h >= min_h {
            total = total.saturating_add(frontier);
        }
    }
    total
}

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
        if rel.var_length {
            output = step_var_length(output, node, rel, seed_is_start, stats);
            work = work.saturating_add(output);
            prev = None;
            continue;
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
                if hop_count.is_some()
                    && stepped == output
                    && node.labels.is_empty()
                    && !rel.types.is_empty()
                {
                    let mut sum = 0_u128;
                    let mut any = false;
                    for rel_type in &rel.types {
                        if let Some(rel_rows) = stats.rel_type_rows(rel_type) {
                            sum = sum.saturating_add(u128::from(rel_rows));
                            any = true;
                        }
                    }
                    if any {
                        return output.saturating_mul(sum.max(1));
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

pub(super) fn walk_work<'a>(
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
