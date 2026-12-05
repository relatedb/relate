//! The companion scan's exact-rerank policy: the stage-1 rerank width, the
//! estimator's rank bar and upper bound, the separation rule, and the
//! [`Reranker`] that rescores into the exact window. Split from the scan
//! orchestration in `exec::vector` so the policy has one home.

use relate_core::Result;

use crate::exec::candidates::{enumerated_node_prop, TopWindow};
use crate::exec::search_filters::PreparedSearchFilter;
use crate::overlay::ExecGraph;
use crate::vector_config::StorableMetric;
use crate::vector_rabitq::{CompanionQuery, Estimate, RowScalars};
use crate::vector_similarity::{value_coords, PreparedQuery};

use super::node_filters_pass;

/// Rows between cancellation polls in the companion's O(population) loops
/// (ADR-0111): a cancelled statement stops at a chunk boundary instead of
/// burning a full population scan. The poll is one atomic load; one per
/// thousand rows keeps it off the per-row cost.
pub(super) const CANCEL_POLL_ROWS: usize = 1024;

/// The exact-rerank stages of one companion scan: the result window, the
/// bounded set of ids stage 2 already rescored (the survivors; the closing
/// pass retains nothing, ADR-0555), and the graph facts a rescore needs.
/// Methods name the stages so the scan reads as its three steps, and
/// [`Self::rescore`] keeps the retained set at the survivors instead of
/// growing it to the population the closing pass may visit.
pub(super) struct Reranker<'a, 'g, 'f> {
    graph: &'g ExecGraph<'f>,
    property: &'a str,
    metric: StorableMetric,
    query: &'a CompanionQuery,
    prepared: &'a PreparedQuery<'a>,
    filters: &'a [PreparedSearchFilter<'a>],
    top: TopWindow,
    reranked: std::collections::HashSet<i64>,
}

impl<'a, 'g, 'f> Reranker<'a, 'g, 'f> {
    pub(super) fn new(
        graph: &'g ExecGraph<'f>,
        property: &'a str,
        metric: StorableMetric,
        query: &'a CompanionQuery,
        prepared: &'a PreparedQuery<'a>,
        filters: &'a [PreparedSearchFilter<'a>],
        limit: usize,
    ) -> Self {
        Self {
            graph,
            property,
            metric,
            query,
            prepared,
            filters,
            top: TopWindow::vector_window(limit),
            reranked: std::collections::HashSet::new(),
        }
    }

    /// The metric's estimate of one coded row (the stage-1 rank and the
    /// closing pass's upper bound).
    pub(super) fn estimate(&self, bits: &[u64], scalars: &RowScalars) -> Estimate {
        match self.metric {
            StorableMetric::Cosine => self.query.cosine(bits, scalars),
            StorableMetric::Euclidean => self.query.neg_squared_distance(bits, scalars),
        }
    }

    /// The exact user score of `id`'s stored vector, if the carrier has one.
    fn exact_score(&self, id: i64) -> Option<f64> {
        let value = enumerated_node_prop(self.graph, id, self.property);
        value
            .as_ref()
            .and_then(value_coords)
            .and_then(|coords| coords.score(self.metric, self.prepared))
    }

    /// Score `id` into the window, recording it so later stages skip it. The
    /// stage-2 path, whose ids are bounded by the rerank width and the
    /// uncodable carriers.
    pub(super) fn rerank(&mut self, id: i64) -> Result<()> {
        if self.reranked.insert(id) {
            self.rescore(id)?;
        }
        Ok(())
    }

    /// Score `id` into the window without retaining it: the closing pass
    /// visits each coded row at most once, so it needs no visit set and the
    /// retained set stays bounded (ADR-0555). The stage-2 uncodable carriers
    /// also enter through here — the companion's own `exact` set is their
    /// membership test, never a second per-search copy.
    pub(super) fn rescore(&mut self, id: i64) -> Result<()> {
        let Some(score) = self.exact_score(id) else {
            return Ok(());
        };
        let graph = self.graph;
        let filters = self.filters;
        self.top
            .push_if_passes(score, id, || node_filters_pass(graph, id, filters))
    }

    /// Stage 2: the exact scores of the estimated window's survivors.
    pub(super) fn rerank_window(&mut self, survivors: TopWindow) -> Result<()> {
        for (id, _) in survivors.into_sorted_rows() {
            self.rerank(id)?;
        }
        Ok(())
    }

    /// The exact window's worst user score, mapped to the estimator's rank
    /// unit (the closing pass's bar).
    fn bar(&self) -> Option<f64> {
        self.top.worst_score().map(|s| rank_bar(self.metric, s))
    }

    /// Stage 3, the rerank guarantee: a row outside the survivors can still
    /// belong to the exact top-k while its estimate's upper bound reaches the
    /// window's bar. One more pass rescored every such row, re-reading the bar
    /// after each; a row skipped earlier stays out because the bar only rises
    /// as better exact rows enter, so no skipped row can reach a later bar.
    /// This replaces the former bounded pass, which dropped any row beyond a
    /// second rerank width and so had no guarantee at all (ADR-0424).
    ///
    /// Resource guards. Memory is the window and the survivor id set — the
    /// per-row estimate is recomputed here rather than retained, and the
    /// uncodable carriers are tested against the companion's own `exact` set
    /// (ADR-0555), one popcount pass. The exact work is one score per
    /// qualifying row, each row visited once, so it never exceeds the exact
    /// `Value` sweep's population rescan (the pass degrades to that scan
    /// rather than silently missing rows). The loop polls the statement's
    /// cancellation token every [`CANCEL_POLL_ROWS`] rows, so a cancelled
    /// statement stops at a chunk boundary instead of finishing a full
    /// population scan (ADR-0111).
    ///
    /// The separation skip: a non-survivor's estimate rank is at most the
    /// window's worst retained rank, so its upper bound is at most that rank
    /// plus the largest error seen. When that sum is below the exact bar no
    /// non-survivor can enter, and the pass — and its second popcount sweep —
    /// is skipped without weakening the guarantee. The bound uses the largest
    /// error seen, so it separates well-separated windows (most wider ones on
    /// real embeddings) and fails on unstructured data, where the pass runs.
    pub(super) fn closing_pass(
        &mut self,
        companion: &crate::graph::VectorCompanion,
        window_rank: Option<f64>,
        max_err: f64,
    ) -> Result<()> {
        if window_separates(self.bar(), window_rank, max_err) {
            return Ok(());
        }
        for (row, (id, bits, scalars)) in companion.rows().enumerate() {
            if row % CANCEL_POLL_ROWS == 0 {
                self.graph.check_cancelled()?;
            }
            if self.reranked.contains(&id) || companion.is_exact(id) {
                continue;
            }
            let upper = estimate_upper(self.estimate(bits, scalars));
            if upper_reaches_bar(upper, self.bar()) {
                self.rescore(id)?;
            }
        }
        Ok(())
    }

    pub(super) fn into_top(self) -> TopWindow {
        self.top
    }
}

/// The stage-1 rerank width: `expansion x limit`, at least `limit`, and
/// bounded by `max(population, limit)` — so it never exceeds the coded
/// population when the population can fill the window. The expansion is a
/// validated finite positive value
/// ([`crate::vector_config::COMPANION_MAX_EXPANSION`]); [`TopWindow`] caps
/// its reserved capacity and its heap only ever grows to the population, so
/// an outsized product cannot allocate past the rows.
pub(super) fn companion_width(expansion: f64, limit: usize, population: usize) -> usize {
    let scaled = (expansion * limit as f64).ceil() as usize;
    scaled.max(limit).min(population.max(limit))
}

/// A value that must be finite for a bound to hold: a non-finite value means
/// "no bound" and is treated as [`f64::INFINITY`], never dropped.
pub(super) fn finite_or_infinity(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        f64::INFINITY
    }
}

/// The estimator's upper bound on a row's rank, conservative over a non-finite
/// estimate: a `NaN`/`inf` estimate — which the range guards in the quantizer
/// make unreachable — is treated as "could belong" rather than silently
/// dropped by a `NaN >= bar` comparison.
pub(super) fn estimate_upper(e: Estimate) -> f64 {
    finite_or_infinity(e.rank) + finite_or_infinity(e.err)
}

/// Whether the exact window provably separates the top-k: a non-survivor's
/// estimate rank is at most the window's worst retained rank, so its upper
/// bound is at most that rank plus the largest error seen. The window never
/// filling means every coded row is a survivor (separated); no exact bar yet
/// means any row could still fill the window (not separated).
pub(super) fn window_separates(bar: Option<f64>, window_rank: Option<f64>, max_err: f64) -> bool {
    // No exact bar yet → not separated; a bar with an unfilled window → every
    // coded row was a survivor; otherwise the window's worst rank plus the
    // largest error must stay below the bar.
    bar.is_some_and(|bar| window_rank.is_none_or(|window_rank| window_rank + max_err < bar))
}

/// Whether a row's upper bound reaches the exact window's bar (`None` while
/// the window has room lets every row in).
pub(super) fn upper_reaches_bar(upper: f64, bar: Option<f64>) -> bool {
    bar.is_none_or(|bar| upper >= bar)
}

/// The estimator's ranking unit at which an exact score `score` (the user
/// scores of ADR-0256) sits, with a slack covering the float32 rounding
/// chain: cosine ranks by the raw cosine (`score = (cosine + 1) / 2`),
/// euclidean by the negated squared distance (`score = 1 / (1 + d^2)`).
pub(super) fn rank_bar(metric: StorableMetric, score: f64) -> f64 {
    const SLACK: f64 = 1e-6;
    match metric {
        StorableMetric::Cosine => 2.0 * score - 1.0 - SLACK,
        StorableMetric::Euclidean => -(1.0 / score - 1.0) * (1.0 + SLACK) - SLACK,
    }
}
