//! Trail-free, consumer-aware execution of a routed shortest-path pattern.
//!
//! When the downstream consumer only observes path counts (`count(*)`) and/or
//! path lengths (`length(p)`, `min/max/sum/avg(length(p))`, `length(p)`
//! grouping or projection) and no unlowered predicate inspects the path or
//! relationship variable, this driver emits `(bound_row, depth, count)`
//! partitions directly from the BFS/DAG engine without reconstructing a
//! single `Vec<RelId>` trail or materializing a `Value::Path`.
//!
//! - `allShortestPaths` / `ALL SHORTEST` / `SHORTEST 1 GROUP`: counts exact
//!   shortest-path multiplicity over the predecessor DAG in
//!   `O(|V_dag| + |E_dag|)` (`Search::all_shortest_count`, `Layer::count_and_depth`,
//!   `Search::closed_count`).
//! - `shortestPath` / `SHORTEST 1` / `ANY SHORTEST`: computes shortest
//!   distance only (`count = 1`), reading depth directly from the multi-source
//!   sweep on batched fans without any per-pair search.
//! - `SHORTEST k` / `SHORTEST k GROUPS`: counts trails per length class via
//!   `ClassWalk` without tie-break heap retention or `Path` construction,
//!   stopping early once `k` trails are counted.

use std::cell::Cell;
use std::collections::HashSet;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Error, NodeId, Result};
use relate_ir::{MatchMode, PathPattern};

use crate::ctx::ExecCtx;
use crate::eval::expr_vars;
use crate::exec::gpm::{gpm_bind_node, GpmFilters};
use crate::exec::pushdown::{residual_ok, Residual};
use crate::hash_seed::IdMap;
use crate::row::Row;
use crate::shortest::class_walk::ClassWalk;
use crate::shortest::layered::{CountOutcome, Layer, ShortestCount};
use crate::shortest::Search;
use crate::UsedSet;

use super::anchor::Anchor;
use super::fan_drivers::{FanConsumer, FanSource};
use super::guard::{route_shape, Keep, Spelling};
use super::route::{PartitionArm, Route};
use super::RouteCaches;

#[cfg(test)]
thread_local! {
    static COUNTED_OFF: Cell<bool> = const { Cell::new(false) };
    static COUNTED_RUNS: Cell<u64> = const { Cell::new(0) };
}

/// Run `f` with the trail-free shortest-path fold disabled on this thread
/// (for differential parity tests against the trail-constructing path).
#[cfg(test)]
pub(crate) fn without_shortest_count<T>(f: impl FnOnce() -> T) -> T {
    crate::exec::test_support::with_flag_disabled(&COUNTED_OFF, f)
}

/// Take and reset this thread's count of trail-free counted route runs.
#[cfg(test)]
pub(crate) fn take_counted_runs() -> u64 {
    COUNTED_RUNS.with(|c| c.replace(0))
}

#[inline(always)]
fn note_counted_run() {
    #[cfg(test)]
    COUNTED_RUNS.with(|c| c.set(c.get() + 1));
}

pub(super) fn counted_enabled() -> bool {
    #[cfg(test)]
    if COUNTED_OFF.with(Cell::get) || super::FORCE_GPM.with(Cell::get) {
        return false;
    }
    true
}

/// Whether the trail-free driver answered the pattern or declined to the
/// trail-constructing path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CountedOutcome {
    Taken,
    Declined,
}

/// Callback invoked once per surviving `(start, end)` partition with the
/// bound endpoint row, shortest path length (`depth`), and exact path
/// multiplicity (`count >= 1`). Returning `Ok(true)` halts the route early.
pub(super) type PartitionCallback<'a> = &'a mut dyn FnMut(&Row, u32, u128) -> Result<bool>;

/// Run `path` on the trail-free shortest-path driver for one entering `row`.
/// Returns `Ok(CountedOutcome::Declined)` before touching `on_partition` if
/// the shape or predicates require trail construction, or if any partition's
/// exact path count overflows `u128`.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_counted_route<'a>(
    ctx: ExecCtx<'a>,
    path: &'a PathPattern,
    filters: &'a GpmFilters,
    caches: &'a RouteCaches,
    row: &'a Row,
    used: &UsedSet,
    match_mode: MatchMode,
    residual: &'a Residual<'a>,
    on_partition: PartitionCallback<'_>,
) -> Result<CountedOutcome> {
    if !counted_enabled() {
        return Ok(CountedOutcome::Declined);
    }
    let spelling = Spelling::of(path);
    let Some(shape) = route_shape(path, filters, match_mode, used, row, ctx.params, spelling)
    else {
        return Ok(CountedOutcome::Declined);
    };
    let halt = Cell::new(false);
    let Some(route) = Route::try_new_with(ctx, path, row, shape, residual, &halt, caches) else {
        return Ok(CountedOutcome::Declined);
    };
    if !route.admits_counted() {
        return Ok(CountedOutcome::Declined);
    }
    let outcome = route.run_counted(on_partition)?;
    if outcome == CountedOutcome::Taken {
        super::note_route_run();
        note_counted_run();
    }
    Ok(outcome)
}

/// How a non-self partition obtains its `(depth, count)` summary.
enum CountSource<'a> {
    /// Pair search (with reach-cache check).
    Pair,
    /// Single-source fan layer with shared per-origin DAG memo.
    Layer {
        layer: &'a Layer<'a>,
        far: NodeId,
        memo: &'a mut IdMap<NodeId, u128>,
        charge: &'a mut WorkspaceCharge,
    },
    /// Multi-source sweep already proved the exact shortest `depth`.
    Swept { depth: u32 },
    /// Self-pair (`s == e`): no external pair source.
    SelfPair,
}

/// Trail-free [`FanConsumer`] riding the shared fan driver in `fan_drivers.rs`.
struct CountedFan<'a, 'b> {
    overflowed: &'a Cell<bool>,
    on_partition: PartitionCallback<'b>,
    memo: IdMap<NodeId, u128>,
    charge: WorkspaceCharge,
}

impl FanConsumer for CountedFan<'_, '_> {
    fn allow_batched(&self, route: &Route<'_>) -> bool {
        // Multi-source sweep does not apply per-interior-node QPP filters, so
        // keep interior-filtered fans on the per-origin path.
        !route.search.filters_interior()
    }

    fn begin_origin(&mut self) {
        self.memo.clear();
    }

    fn partition(
        &mut self,
        route: &Route<'_>,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        source: FanSource<'_>,
    ) -> Result<()> {
        let count_source = match source {
            FanSource::SelfPair => CountSource::SelfPair,
            FanSource::Layered { .. } if route.search.filters_interior() => CountSource::Pair,
            FanSource::Layered { layer, far, .. } => CountSource::Layer {
                layer,
                far,
                memo: &mut self.memo,
                charge: &mut self.charge,
            },
            FanSource::Swept { depth } => CountSource::Swept { depth },
        };
        route.partition_counted(s, e, srow, count_source, self.overflowed, self.on_partition)
    }
}

impl Route<'_> {
    /// Whether this route can execute without building any trails: no
    /// per-trail filter, no keyword-selector path residual, and no endpoint
    /// residual referencing a QPP inner variable.
    fn admits_counted(&self) -> bool {
        if self.filters.path.is_some() || self.filters.has_keyword_path_residual {
            return false;
        }
        if let Some(inner) = &self.shape.qpp_inner {
            let mut vars = HashSet::new();
            for expr in &self.filters.endpoint {
                expr_vars(expr, &mut vars);
            }
            for np in [inner.head.pattern, inner.tail.pattern] {
                if np
                    .variable
                    .as_ref()
                    .is_some_and(|v| v.with_str(|s| vars.contains(s)))
                {
                    return false;
                }
            }
        }
        true
    }

    fn run_counted(&self, on_partition: PartitionCallback<'_>) -> Result<CountedOutcome> {
        if self.search.min > self.search.max {
            return Ok(CountedOutcome::Taken);
        }
        let Some(anchor) = self.anchor()? else {
            return Ok(CountedOutcome::Declined);
        };
        #[cfg(test)]
        super::anchor::note_anchor(anchor.arm());
        let overflowed = Cell::new(false);
        match anchor {
            Anchor::Pair { starts, ends } => {
                self.each_of(starts.ids(), |s| {
                    self.each_of(ends.ids(), |e| {
                        self.pair_partition_counted(s, e, &overflowed, on_partition)
                    })
                })?;
            }
            Anchor::Fan { origins, way, far } => {
                let mut fan = CountedFan {
                    overflowed: &overflowed,
                    on_partition,
                    memo: IdMap::default(),
                    charge: WorkspaceCharge::empty(),
                };
                self.fan_origins_with(&origins, way, far.as_ref(), &mut fan)?;
            }
            Anchor::Loop { starts } => {
                self.each_of(&starts, |s| {
                    self.self_partition_counted(s, &overflowed, on_partition)
                })?;
            }
        }
        if overflowed.get() {
            Ok(CountedOutcome::Declined)
        } else {
            Ok(CountedOutcome::Taken)
        }
    }

    fn pair_partition_counted(
        &self,
        s: NodeId,
        e: NodeId,
        overflowed: &Cell<bool>,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        let Some(srow) = self.bind_start(s)? else {
            return Ok(());
        };
        let source = if s == e {
            CountSource::SelfPair
        } else {
            CountSource::Pair
        };
        self.partition_counted(s, e, &srow, source, overflowed, on_partition)
    }

    fn self_partition_counted(
        &self,
        s: NodeId,
        overflowed: &Cell<bool>,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        let Some(srow) = self.bind_start(s)? else {
            return Ok(());
        };
        self.partition_counted(s, s, &srow, CountSource::SelfPair, overflowed, on_partition)
    }

    fn partition_counted(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        source: CountSource<'_>,
        overflowed: &Cell<bool>,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        if !self.node_ok(e, self.shape.end, srow)? {
            return Ok(());
        }
        if self.common_end_dropped(s, e, srow)? {
            return Ok(());
        }
        match self.arm {
            PartitionArm::Filtered => Err(Error::internal(
                "filtered shortest-path route reached trail-free counted partition",
            )),
            PartitionArm::Plain | PartitionArm::Counted(Keep::Paths(1)) => {
                self.plain_partition_counted(s, e, srow, source, overflowed, on_partition)
            }
            PartitionArm::Counted(keep) => {
                self.select_k_counted(s, e, srow, keep, overflowed, on_partition)
            }
        }
    }

    fn plain_partition_counted(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        source: CountSource<'_>,
        overflowed: &Cell<bool>,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        if s == e && self.search.min == 0 {
            return self.emit_counted(e, srow, 0, 1, on_partition);
        }
        if !self.qpp_endpoints_admitted(s, e)? {
            return Ok(());
        }
        let outcome = if s == e {
            self.search.closed_count(s)?
        } else {
            match source {
                CountSource::Pair => {
                    if self.caches.reach.unreachable(&self.search, s, e)? {
                        CountOutcome::None
                    } else {
                        self.search.pair_count(s, e)?
                    }
                }
                CountSource::Layer {
                    layer,
                    far,
                    memo,
                    charge,
                } => layer.count_and_depth(self.ctx.graph, far, self.search.all, memo, charge)?,
                CountSource::Swept { depth } => {
                    if !self.search.all {
                        CountOutcome::Some(ShortestCount { depth, count: 1 })
                    } else {
                        Search {
                            max: depth,
                            ..self.search.clone()
                        }
                        .all_shortest_count(s, e)?
                    }
                }
                CountSource::SelfPair => {
                    return Err(Error::internal(
                        "a non-self counted partition has no count source",
                    ));
                }
            }
        };
        match outcome {
            CountOutcome::None => Ok(()),
            CountOutcome::Some(ShortestCount { depth, count }) => {
                self.emit_counted(e, srow, depth, count, on_partition)
            }
            CountOutcome::Overflow => {
                overflowed.set(true);
                self.halt.set(true);
                Ok(())
            }
        }
    }

    fn select_k_counted(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        keep: Keep,
        overflowed: &Cell<bool>,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        let max = self.walk_max();
        let mut walk = ClassWalk::new(&self.search, s, e);
        let mut taken = 0usize;
        let mut endpoints_checked = false;
        for length in self.shape.min..=max {
            if self.halted() {
                break;
            }
            if length > 0 && !endpoints_checked {
                endpoints_checked = true;
                if !self.qpp_endpoints_admitted(s, e)? {
                    break;
                }
            }
            let full = match keep {
                Keep::Groups(k) => {
                    let mut class_count: u128 = 0;
                    let mut class_overflow = false;
                    walk.each_trail(length, |_, _| {
                        match class_count.checked_add(1) {
                            Some(next) => class_count = next,
                            None => {
                                class_overflow = true;
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    })?;
                    if class_overflow {
                        overflowed.set(true);
                        self.halt.set(true);
                        return Ok(());
                    }
                    if class_count > 0 {
                        self.emit_counted(e, srow, length, class_count, on_partition)?;
                        taken += 1;
                    }
                    taken >= k
                }
                Keep::Paths(k) => {
                    let need = (k - taken) as u128;
                    let mut class_count: u128 = 0;
                    walk.each_trail(length, |_, _| {
                        class_count += 1;
                        Ok(class_count >= need)
                    })?;
                    if class_count > 0 {
                        self.emit_counted(e, srow, length, class_count, on_partition)?;
                        taken += class_count as usize;
                    }
                    taken >= k
                }
            };
            if full || self.halted() || walk.unreachable() || walk.complete() {
                break;
            }
        }
        Ok(())
    }

    fn emit_counted(
        &self,
        e: NodeId,
        srow: &Row,
        depth: u32,
        count: u128,
        on_partition: PartitionCallback<'_>,
    ) -> Result<()> {
        if count == 0 || self.halted() {
            return Ok(());
        }
        self.ctx.graph.cancel_tick()?;
        let mut row = srow.clone();
        if !gpm_bind_node(self.ctx.graph, self.shape.end, e, &mut row) {
            return Ok(());
        }
        if !self.filters.endpoint.is_empty() {
            let residual = Residual {
                conjuncts: &self.filters.endpoint,
                scope: self.filters.scope,
            };
            if !residual_ok(self.ctx.graph, &row, self.ctx.params, &residual)? {
                return Ok(());
            }
        }
        let stop = on_partition(&row, depth, count)?;
        self.note_emitted();
        if stop {
            self.halt.set(true);
        }
        Ok(())
    }
}
