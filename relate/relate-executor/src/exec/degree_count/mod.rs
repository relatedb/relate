//! Composable `O(1)` degree-count helpers backed by adjacency endpoint-label
//! homogeneity and clean-adjacency proofs (ADR-0739).
//!
//! Invoked directly inside `morsel_agg`, `morsel_pipeline`, and
//! `kernels/chain_tally` — no separate top-level executor rung.

#[cfg(test)]
mod label_or_tests;
mod star;
#[cfg(test)]
mod star_tests;
pub(crate) use star::try_fold_star_degree_count;

use relate_core::{Error, NodeId, Result};
use relate_ir::{Direction, RelPattern};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::graph::{AdjReadGuards, EndpointLabelFilter};
use crate::overlay::ExecGraph;
use crate::store::RelTypes;

use super::kernels::matcher::{self, Chain, Hop};
use super::kernels::program::{labels_servable, NodeTarget, Prog};
use super::kernels::scan_segment;
use super::morsel_node_filter::PreparedNodeFilter;
use super::morsel_pipeline::{MorselChunk, MorselSink};
use super::pushdown::Residual;
use super::WalkTallies;

/// Consistency-windowed proof that a directed hop's typed adjacency length is
/// exact and every reached endpoint satisfies the pattern's static labels.
pub(crate) struct ProvenHop {
    pub(crate) dir: Direction,
    pub(crate) types: RelTypes,
    pub(crate) type_ids: Vec<u32>,
    pub(crate) has_self_loops: bool,
    pub(crate) write_epoch: u64,
}

/// Whether `target` constrains only static labels (no dynamic label expression,
/// property map, inline `WHERE`, or compiled predicate) — read from the
/// compiled vocabulary: `compile_node` declines an inline `WHERE` and a
/// label requirement the retained list cannot serve, and leaves `prog`
/// bare exactly when nothing else was compiled, so a bare program over a
/// servable pattern is the one labels-only proof.
pub(crate) fn is_labels_only(target: &NodeTarget<'_>) -> bool {
    labels_servable(target.pattern) && matches!(target.prog, Prog::Bare)
}

impl ProvenHop {
    /// Attempt to prove `O(1)` degree exactness and endpoint-label homogeneity
    /// for a hop reaching `endpoint` in `dir` (`Direction::Both` is proven only
    /// when the hop's types carry zero live self-loops and both endpoint sides
    /// are label-homogeneous).
    pub(crate) fn prove(
        ctx: ExecCtx<'_>,
        rel: &RelPattern,
        dir: Direction,
        endpoint: &NodeTarget<'_>,
    ) -> Option<Self> {
        if rel.var_length || !matcher::rel_plain(rel) || !rel.types_are_complete_filter() {
            return None;
        }
        if !is_labels_only(endpoint) {
            return None;
        }

        let types = ctx.graph.rel_types_of(rel);
        let ids_iter = types.ids()?;
        let mut type_ids: Vec<u32> = ids_iter.collect();
        type_ids.sort_unstable();
        type_ids.dedup();

        let (req_labels, any_of) =
            match EndpointLabelFilter::resolve(ctx.graph.base(), endpoint.pattern)? {
                EndpointLabelFilter::Empty if type_ids.is_empty() => (Vec::new(), None),
                EndpointLabelFilter::Empty => return None,
                EndpointLabelFilter::Match { req, any_of } => (req, any_of),
            };

        let proof = ctx
            .graph
            .exact_degree_proof(dir, &type_ids, &req_labels, any_of.as_deref())?;
        Some(Self {
            dir,
            types,
            type_ids,
            has_self_loops: proof.has_self_loops,
            write_epoch: proof.write_epoch,
        })
    }

    /// Read `node`'s exact degree in `O(1)`, recording one `WalkTallies` read.
    #[inline]
    pub(crate) fn degree(&self, graph: &ExecGraph<'_>, node: NodeId, tallies: &WalkTallies) -> u64 {
        tallies.walk();
        graph
            .base()
            .typed_adj_len_ids(node, self.dir, &self.type_ids) as u64
    }

    /// Read `node`'s exact degree in `O(1)` under a caller-held per-morsel
    /// [`AdjReadGuards`], recording one `WalkTallies` read without re-locking.
    #[inline]
    pub(crate) fn degree_with_guards(
        &self,
        guards: &AdjReadGuards<'_>,
        node: NodeId,
        tallies: &WalkTallies,
    ) -> u64 {
        tallies.walk();
        guards.typed_adj_len_ids(node, self.dir, &self.type_ids) as u64
    }

    /// Re-verify that no write started, committed, or aborted since this proof
    /// was captured.
    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        graph.exact_degree_still_valid(self.write_epoch)
    }
}

/// Filter `candidates` in `BATCH_ROWS` chunks through `PreparedNodeFilter`
/// (`NodeBytecode`, ADR-0720), invoking `on_node` for each surviving node.
pub(crate) fn filter_nodes_batched(
    ctx: ExecCtx<'_>,
    target: &NodeTarget<'_>,
    candidates: &[NodeId],
    mut on_node: impl FnMut(NodeId) -> Result<()>,
) -> Result<()> {
    let mut filter = PreparedNodeFilter::prepare(ctx, target)?;
    for batch in candidates.chunks(BATCH_ROWS) {
        ctx.graph.cancel_tick()?;
        let mut mask = SelectionMask::all_set(batch.len());
        filter.filter_batch(ctx, batch, &mut mask)?;
        if mask.count_ones(batch.len()) == 0 {
            continue;
        }
        for idx in mask.iter_set(batch.len()) {
            on_node(batch[idx])?;
        }
    }
    Ok(())
}

/// Intersection of two sorted, deduplicated type-id slices.
fn intersect_type_ids(a: &[u32], b: &[u32]) -> Vec<u32> {
    a.iter().copied().filter(|id| b.contains(id)).collect()
}

/// Proven pair of outer hops for a directed 2-hop degree-product count around
/// middle node `b` (`(a)-[r1]-(b)-[r2]-(c)`).
pub(crate) struct TwoHopDegreePlan {
    proven1: ProvenHop,
    proven2: ProvenHop,
    overlap_ids: Vec<u32>,
    same_dir: bool,
}

impl TwoHopDegreePlan {
    /// Count live self-loops on `node` whose type is in `self.overlap_ids`,
    /// scanning whichever side of `(proven1, proven2)` has smaller degree.
    fn count_self_loops(
        &self,
        graph: &ExecGraph<'_>,
        node: NodeId,
        d1: u64,
        d2: u64,
        tallies: &WalkTallies,
    ) -> Result<u64> {
        let (scan_hop, exact_match) = if d1 <= d2 {
            (
                &self.proven1,
                self.overlap_ids.len() == self.proven1.type_ids.len(),
            )
        } else {
            (
                &self.proven2,
                self.overlap_ids.len() == self.proven2.type_ids.len(),
            )
        };
        let ts = graph.snapshot_ts();
        let mut loops = 0u64;
        graph.try_for_each_hop_resolved::<Error>(
            node,
            scan_hop.dir,
            &scan_hop.types,
            |rid, peer| {
                graph.cancel_tick()?;
                tallies.walk();
                if peer == node
                    && (exact_match
                        || graph
                            .base()
                            .rel_identity_at(rid, ts)
                            .is_some_and(|(_, _, tid)| self.overlap_ids.contains(&tid)))
                {
                    loops += 1;
                }
                Ok(())
            },
        )?;
        Ok(loops)
    }
    /// Prove that both outer endpoints of a 2-hop chain are unfiltered and
    /// label-homogeneous with clean adjacency.
    pub(crate) fn prove(ctx: ExecCtx<'_>, chain: &Chain<'_>) -> Option<Self> {
        let [first, second] = chain.hops.as_slice() else {
            return None;
        };
        if first.expand_into.is_some()
            || second.expand_into.is_some()
            || !chain.cross_filters.is_empty()
            || matches!(first.traverse, Direction::Both)
            || matches!(second.traverse, Direction::Both)
        {
            return None;
        }
        let proven1 = ProvenHop::prove(ctx, first.rel, first.traverse.flip(), &chain.start)?;
        let proven2 = ProvenHop::prove(ctx, second.rel, second.traverse, &second.target)?;
        if proven1.write_epoch != proven2.write_epoch {
            return None;
        }
        let overlap_ids = intersect_type_ids(&proven1.type_ids, &proven2.type_ids);
        let same_dir = first.traverse == second.traverse;
        Some(Self {
            proven1,
            proven2,
            overlap_ids,
            same_dir,
        })
    }

    /// Evaluate the degree-product path count for one admitted middle node `b`
    /// under a caller-held per-morsel [`AdjReadGuards`]. Returns `Err((d1, d2))`
    /// only in the rare self-loop-overlap case where the caller must drop
    /// `guards` before finishing via [`Self::finish_self_loop_overlap`].
    #[inline]
    pub(crate) fn eval_middle_node_with_guards(
        &self,
        guards: &AdjReadGuards<'_>,
        b: NodeId,
        tallies: &WalkTallies,
    ) -> std::result::Result<u128, (u64, u64)> {
        let d1 = self.proven1.degree_with_guards(guards, b, tallies);
        if d1 == 0 {
            return Ok(0);
        }
        let d2 = self.proven2.degree_with_guards(guards, b, tallies);
        if d2 == 0 {
            return Ok(0);
        }
        let has_overlap_self_loops = self.same_dir
            && !self.overlap_ids.is_empty()
            && self.proven1.has_self_loops
            && self.proven2.has_self_loops;
        let overlap: u128 = if self.overlap_ids.is_empty() {
            0
        } else if self.same_dir {
            if !has_overlap_self_loops {
                0
            } else {
                return Err((d1, d2));
            }
        } else if self.overlap_ids == self.proven1.type_ids {
            u128::from(d1)
        } else if self.overlap_ids == self.proven2.type_ids {
            u128::from(d2)
        } else {
            tallies.walk();
            u128::from(guards.typed_adj_len_ids(b, self.proven1.dir, &self.overlap_ids) as u64)
        };
        Ok(u128::from(d1) * u128::from(d2) - overlap)
    }

    /// Complete the rare self-loop-overlap case deferred by
    /// [`Self::eval_middle_node_with_guards`] after dropping [`AdjReadGuards`].
    pub(crate) fn finish_self_loop_overlap(
        &self,
        graph: &ExecGraph<'_>,
        b: NodeId,
        d1: u64,
        d2: u64,
        tallies: &WalkTallies,
    ) -> Result<u128> {
        let loops = u128::from(self.count_self_loops(graph, b, d1, d2, tallies)?);
        Ok((u128::from(d1) * u128::from(d2)).saturating_sub(loops))
    }

    /// Evaluate the degree-product path count for one admitted middle node `b`.
    pub(crate) fn eval_middle_node(
        &self,
        graph: &ExecGraph<'_>,
        b: NodeId,
        tallies: &WalkTallies,
    ) -> Result<u128> {
        let res = {
            let guards = graph.base().adj_read_guards();
            self.eval_middle_node_with_guards(&guards, b, tallies)
        };
        match res {
            Ok(paths) => Ok(paths),
            Err((d1, d2)) => self.finish_self_loop_overlap(graph, b, d1, d2, tallies),
        }
    }

    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        self.proven1.is_still_valid(graph)
    }

    /// Evaluate the degree-product count for each admitted middle node in
    /// `middle_candidates`, invoking `emit(middle_node, path_count)` whenever
    /// `path_count > 0`. Returns `Ok(true)` if the proof remained valid across
    /// the entire pass, or `Ok(false)` if a concurrent write intervened.
    pub(crate) fn run(
        &self,
        ctx: ExecCtx<'_>,
        middle_target: &NodeTarget<'_>,
        middle_candidates: &[NodeId],
        mut emit: impl FnMut(NodeId, u128) -> Result<()>,
    ) -> Result<bool> {
        let graph = ctx.graph;
        let _retained = graph.retain_bytes(
            u64::try_from(std::mem::size_of_val(middle_candidates))
                .expect("a heap byte count fits u64 on every supported target"),
        )?;
        let tallies = WalkTallies::default();

        filter_nodes_batched(ctx, middle_target, middle_candidates, |b| {
            let paths = self.eval_middle_node(graph, b, &tallies)?;
            if paths > 0 {
                emit(b, paths)?;
            }
            Ok(())
        })?;

        Ok(self.is_still_valid(graph))
    }
}

/// Ungrouped 2-hop degree-product count for `kernels/chain_tally.rs` (ADR-0739).
pub(crate) fn try_two_hop_ungrouped_count(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    residual: &Residual<'_>,
) -> Result<Option<u128>> {
    let Some(plan) = TwoHopDegreePlan::prove(ctx, chain) else {
        return Ok(None);
    };
    let middle_target = &chain.hops[0].target;
    let middle_candidates = scan_segment(ctx, middle_target, residual)?;
    let mut total: u128 = 0;
    if !plan.run(ctx, middle_target, &middle_candidates, |_, paths| {
        total += paths;
        Ok(())
    })? {
        return Ok(None);
    }
    Ok(Some(total))
}

/// Precomputed terminal-hop degree short-circuit for a `k`-hop chain (`k >= 2`)
/// whose final hop is non-`expand_into`, unfiltered, and endpoint-label
/// homogeneous (ADR-0739).
pub(crate) struct TerminalHopCount {
    proven: ProvenHop,
    /// For each prior hop `i in 0..(k - 1)`:
    /// - `Some(true)`: every rel admitted by hop `i` has a type in `proven.type_ids`
    /// - `Some(false)`: no rel admitted by hop `i` can have a type in `proven.type_ids`
    /// - `None`: mixed or untyped hop `i`, check `rel_identity_at` when incident
    ///
    /// Stored empty when every prior hop is `Some(false)`, serving as an `O(1)`
    /// no-overlap fast-path without parallel state.
    prefix_type_overlap: Vec<Option<bool>>,
}

impl TerminalHopCount {
    /// Prove that the final hop of `chain` (`chain.hops.len() >= 2`) can be
    /// answered in `O(1)` by degree minus lineage overlap.
    pub(crate) fn prove(ctx: ExecCtx<'_>, chain: &Chain<'_>) -> Option<Self> {
        let k = chain.hops.len();
        if k < 2 {
            return None;
        }
        if chain.cross_filters.iter().any(|f| f.max_slot() >= k) {
            return None;
        }
        let last = &chain.hops[k - 1];
        if last.expand_into.is_some() {
            return None;
        }
        let proven = ProvenHop::prove(ctx, last.rel, last.traverse, &last.target)?;
        let mut prefix_type_overlap = Vec::with_capacity(k - 1);
        for hop in &chain.hops[..k - 1] {
            let prior_types = ctx.graph.rel_types_of(hop.rel);
            let overlap = match prior_types.ids() {
                None => None,
                Some(ids) => {
                    let prior_ids: Vec<u32> = ids.collect();
                    if prior_ids.is_empty() {
                        Some(false)
                    } else if prior_ids.iter().all(|id| proven.type_ids.contains(id)) {
                        Some(true)
                    } else if prior_ids.iter().all(|id| !proven.type_ids.contains(id)) {
                        Some(false)
                    } else {
                        None
                    }
                }
            };
            prefix_type_overlap.push(overlap);
        }
        if prefix_type_overlap.iter().all(|o| *o == Some(false)) {
            prefix_type_overlap.clear();
        }
        Some(Self {
            proven,
            prefix_type_overlap,
        })
    }

    #[inline]
    pub(crate) fn write_epoch(&self) -> u64 {
        self.proven.write_epoch
    }

    /// Exact number of valid final-hop completions when `prefix_hops` starts at
    /// `overlap_offset` in the original chain (e.g. `overlap_offset = 1` when
    /// hop 0 was folded into a head-hop weight), reading degrees under a
    /// caller-held per-morsel [`AdjReadGuards`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn completions_with_guards(
        &self,
        ctx: ExecCtx<'_>,
        guards: &AdjReadGuards<'_>,
        chunk: &MorselChunk,
        r: usize,
        prefix_hops: &[Hop<'_>],
        overlap_offset: usize,
        tallies: &WalkTallies,
    ) -> u64 {
        let b = chunk.nodes[prefix_hops.len()][r];
        let deg = self.proven.degree_with_guards(guards, b, tallies);
        if deg == 0 || self.prefix_type_overlap.is_empty() {
            return deg;
        }
        let mut excluded = 0u64;
        let ts = ctx.graph.snapshot_ts();
        for (i, hop) in prefix_hops.iter().enumerate() {
            let overlap = self.prefix_type_overlap[i + overlap_offset];
            if overlap == Some(false) {
                continue;
            }
            let rid = chunk.rels[i][r];
            let (from, to, cached_tid) = match hop.traverse {
                Direction::Outgoing => (chunk.nodes[i][r], chunk.nodes[i + 1][r], None),
                Direction::Incoming => (chunk.nodes[i + 1][r], chunk.nodes[i][r], None),
                Direction::Both if matches!(self.proven.dir, Direction::Both) => {
                    (chunk.nodes[i][r], chunk.nodes[i + 1][r], None)
                }
                Direction::Both => {
                    let Some((start, end, tid)) = ctx.graph.base().rel_identity_at(rid, ts) else {
                        continue;
                    };
                    (start, end, Some(tid))
                }
            };
            let incident = match self.proven.dir {
                Direction::Outgoing => from == b,
                Direction::Incoming => to == b,
                Direction::Both => from == b || to == b,
            };
            if !incident {
                continue;
            }
            let type_matches = match overlap {
                Some(true) => true,
                Some(false) => false,
                None => {
                    let tid = cached_tid
                        .or_else(|| ctx.graph.base().rel_identity_at(rid, ts).map(|(_, _, t)| t));
                    tid.is_some_and(|t| self.proven.type_ids.contains(&t))
                }
            };
            if type_matches {
                excluded += 1;
            }
        }
        deg.saturating_sub(excluded)
    }

    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        self.proven.is_still_valid(graph)
    }
}

/// Both-end degree-count plan for `k >= 3` chains: folds `hops[0]` into an
/// `O(1)` per-node head weight on slot 1 and `hops[k - 1]` into an `O(1)`
/// [`TerminalHopCount`] on slot `k - 1`, traversing only the `k - 2` middle
/// hops in `MorselPipeline`.
pub(crate) struct BothEndDegreePlan {
    pub(crate) head: ProvenHop,
    pub(crate) terminal: TerminalHopCount,
}

impl BothEndDegreePlan {
    /// Prove that both `hops[0]` and `hops[k - 1]` can be folded into `O(1)`
    /// degrees while `hops[1..(k - 1)]` run in `MorselPipeline`.
    pub(crate) fn prove(ctx: ExecCtx<'_>, chain: &Chain<'_>) -> Option<Self> {
        let k = chain.hops.len();
        if k < 3 {
            return None;
        }
        if chain.hops[0].expand_into.is_some()
            || chain.hops[1..].iter().any(|h| h.expand_into == Some(0))
            || chain.cross_filters.iter().any(|f| f.slots().contains(&0))
        {
            return None;
        }
        let terminal = TerminalHopCount::prove(ctx, chain)?;
        let head = ProvenHop::prove(
            ctx,
            chain.hops[0].rel,
            chain.hops[0].traverse.flip(),
            &chain.start,
        )?;
        if head.write_epoch != terminal.write_epoch() {
            return None;
        }
        // Hop 0's relationship types must be completely disjoint from all
        // remaining hops so no head-hop edge can collide under
        // `DifferentRelationships`.
        for hop in &chain.hops[1..] {
            let other = ctx.graph.rel_types_of(hop.rel);
            let ids = other.ids()?;
            if ids.into_iter().any(|id| head.type_ids.contains(&id)) {
                return None;
            }
        }
        Some(Self { head, terminal })
    }

    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        debug_assert_eq!(self.head.write_epoch, self.terminal.write_epoch());
        self.terminal.is_still_valid(graph)
    }
}

/// Head-hop degree-count plan for `k >= 2` chains: folds `hops[0]` into an
/// `O(1)` per-node head weight on slot 1 and runs `hops[1..]` in
/// `MorselPipeline` (batched `NodeBytecode` + parallel work-stealing).
///
/// Exact under `DifferentRelationships` either when `hops[0]`'s relationship
/// types are disjoint from `hops[1..]` (`self_loop_overlap == None`), or when
/// `k == 2` and both hops walk the same directed orientation (where `r1 == r2`
/// can occur only on a self-loop `b == c` whose type is in `self_loop_overlap`).
pub(crate) struct HeadHopDegreePlan {
    pub(crate) head: ProvenHop,
    /// Non-empty sorted type IDs shared between `hops[0]` and `hops[1]` when
    /// `k == 2` same-directed and `head.has_self_loops` is true; `None` when no
    /// self-loop overlap is possible.
    pub(crate) self_loop_overlap: Option<Vec<u32>>,
}

impl HeadHopDegreePlan {
    pub(crate) fn prove(ctx: ExecCtx<'_>, chain: &Chain<'_>) -> Option<Self> {
        let k = chain.hops.len();
        if k < 2 {
            return None;
        }
        if chain.hops[0].expand_into.is_some()
            || chain.hops[1..].iter().any(|h| h.expand_into == Some(0))
            || chain.cross_filters.iter().any(|f| f.slots().contains(&0))
        {
            return None;
        }
        let head = ProvenHop::prove(
            ctx,
            chain.hops[0].rel,
            chain.hops[0].traverse.flip(),
            &chain.start,
        )?;

        let mut disjoint = true;
        for hop in &chain.hops[1..] {
            let other = ctx.graph.rel_types_of(hop.rel);
            let ids = other.ids()?;
            if ids.into_iter().any(|id| head.type_ids.contains(&id)) {
                disjoint = false;
                break;
            }
        }
        if disjoint {
            return Some(Self {
                head,
                self_loop_overlap: None,
            });
        }

        // For 2-hop same-directed chains (`(a)-[r1]->(b)-[r2]->(c)` or both
        // incoming), `r1` and `r2` can collide only on a self-loop `b == c`.
        if k == 2
            && chain.hops[0].traverse == chain.hops[1].traverse
            && !matches!(chain.hops[0].traverse, Direction::Both)
        {
            let hop1_types = ctx.graph.rel_types_of(chain.hops[1].rel);
            let hop1_ids: Vec<u32> = hop1_types.ids()?.collect();
            let overlap = if head.has_self_loops {
                let ov = intersect_type_ids(&head.type_ids, &hop1_ids);
                (!ov.is_empty()).then_some(ov)
            } else {
                None
            };
            return Some(Self {
                head,
                self_loop_overlap: overlap,
            });
        }

        None
    }

    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        self.head.is_still_valid(graph)
    }
}

/// Grouping mode of a `morsel_agg` sink, used to select which degree-count
/// path can populate it directly (ADR-0739).
#[derive(Clone, Copy)]
pub(crate) enum AggGroupMode {
    Ungrouped,
    SingleNode(usize),
    General,
}

/// Minimal interface `morsel_agg::AggregateSink` exposes to the composable
/// degree-count dispatcher.
pub(crate) trait DegreeAggTarget {
    fn group_mode(&self) -> AggGroupMode;
    fn key_uses_slot(&self, node_slot: usize, rel_slot: usize) -> bool;
    fn fetch_key_batches(&mut self, chunk: &MorselChunk);
    fn record_node_count(&mut self, node: NodeId, count: u128) -> Result<()>;
    fn record_chunk_count(&mut self, chunk: &MorselChunk, r: usize, count: u64) -> Result<()>;
}

/// Proved `O(1)` degree-count shortcut for a pure-count `morsel_agg` query
/// (ADR-0739). Proved once and executed through a single serial/parallel
/// driver in `morsel_agg_parallel::run_morsel_agg_degree_plan`.
pub(crate) enum MorselAggDegreePlan<'a> {
    OneHop {
        anchor_slot: usize,
        anchor_target: &'a NodeTarget<'a>,
        proven: ProvenHop,
    },
    TwoHop {
        middle_target: &'a NodeTarget<'a>,
        plan: TwoHopDegreePlan,
    },
    Terminal {
        prefix_len: usize,
        terminal: TerminalHopCount,
    },
}

impl<'a> MorselAggDegreePlan<'a> {
    /// Which `(slot, target)` this proved plan scans as its anchor stream.
    pub(crate) fn anchor(&self, chain: &'a Chain<'a>) -> (usize, &'a NodeTarget<'a>) {
        match self {
            Self::OneHop {
                anchor_slot,
                anchor_target,
                ..
            } => (*anchor_slot, anchor_target),
            Self::TwoHop { middle_target, .. } => (1, middle_target),
            Self::Terminal { .. } => (0, &chain.start),
        }
    }

    /// Prove the highest-leverage `O(1)` degree-count shortcut given which
    /// pattern slots are already bound (`bound_slots[i] == true` when slot `i`
    /// is restricted by the driving table): 1-hop degree count, 2-hop degree
    /// product, or terminal-hop short-circuit.
    pub(crate) fn prove(
        ctx: ExecCtx<'_>,
        chain: &'a Chain<'a>,
        target: &impl DegreeAggTarget,
        bound_slots: &[bool],
    ) -> Option<Self> {
        let hops = chain.hops.len();
        let mode = target.group_mode();

        // 1. 1-hop grouped or ungrouped degree count.
        if hops == 1 && chain.hops[0].expand_into.is_none() && chain.cross_filters.is_empty() {
            let hop = &chain.hops[0];
            let candidate_slots: &[usize] = match mode {
                AggGroupMode::SingleNode(0) => &[0],
                AggGroupMode::SingleNode(1) => &[1],
                AggGroupMode::Ungrouped => &[0, 1],
                _ => &[],
            };
            for &slot in candidate_slots {
                if bound_slots[1 - slot] {
                    continue;
                }
                let (anchor_target, dir, endpoint) = if slot == 0 {
                    (&chain.start, hop.traverse, &hop.target)
                } else {
                    (&hop.target, hop.traverse.flip(), &chain.start)
                };
                if let Some(proven) = ProvenHop::prove(ctx, hop.rel, dir, endpoint) {
                    // Reversing a 1-hop pattern to scan the target end (`slot == 1`)
                    // only saves work when `|E| > |V_anchor|` (average degree > 1);
                    // otherwise keep the written walk direction (preserving ADR-0203
                    // newest-first tie order on small / sparse graphs).
                    if slot == 1 && !bound_slots[1] {
                        let est_edges: u64 = if proven.type_ids.is_empty() {
                            ctx.graph.base().pattern_all_rel_rows()
                        } else {
                            proven
                                .type_ids
                                .iter()
                                .map(|&tid| ctx.graph.base().pattern_rel_type_rows_by_id(tid))
                                .sum()
                        };
                        let est_anchors = super::parallel_budget::seed_node_count(
                            ctx.graph.base(),
                            anchor_target.pattern,
                        );
                        if est_edges <= est_anchors {
                            continue;
                        }
                    }
                    return Some(Self::OneHop {
                        anchor_slot: slot,
                        anchor_target,
                        proven,
                    });
                }
            }
        }

        // 2. 2-hop middle-grouped or ungrouped degree-product count.
        if hops == 2
            && matches!(mode, AggGroupMode::Ungrouped | AggGroupMode::SingleNode(1))
            && !bound_slots[0]
            && !bound_slots[2]
        {
            if let Some(plan) = TwoHopDegreePlan::prove(ctx, chain) {
                return Some(Self::TwoHop {
                    middle_target: &chain.hops[0].target,
                    plan,
                });
            }
        }

        // 3. Terminal-hop degree short-circuit for k >= 2 chains.
        if hops >= 2 && !bound_slots[hops] && !target.key_uses_slot(hops, hops - 1) {
            if let Some(terminal) = TerminalHopCount::prove(ctx, chain) {
                return Some(Self::Terminal {
                    prefix_len: hops - 1,
                    terminal,
                });
            }
        }

        None
    }
}

/// Terminal-hop short-circuit [`MorselSink`] feeding `O(1)` completions into a
/// [`DegreeAggTarget`]. Shared by serial and parallel `morsel_agg`.
pub(crate) struct TerminalAggSink<'a, T> {
    target: &'a mut T,
    terminal: &'a TerminalHopCount,
    prefix_hops: &'a [Hop<'a>],
    bound_prefix: &'a [Option<NodeId>],
    tallies: WalkTallies,
}

impl<'a, T> TerminalAggSink<'a, T> {
    pub(crate) fn new(
        target: &'a mut T,
        terminal: &'a TerminalHopCount,
        prefix_hops: &'a [Hop<'a>],
        bound_prefix: &'a [Option<NodeId>],
    ) -> Self {
        Self {
            target,
            terminal,
            prefix_hops,
            bound_prefix,
            tallies: WalkTallies::default(),
        }
    }
}

impl<T: DegreeAggTarget> MorselSink for TerminalAggSink<'_, T> {
    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        let chunk_len = chunk.len();
        if chunk_len == 0 {
            return Ok(());
        }
        self.target.fetch_key_batches(chunk);
        debug_assert!(chunk_len <= BATCH_ROWS);
        let mut completions_buf = [0u64; BATCH_ROWS];
        {
            let guards = ctx.graph.base().adj_read_guards();
            for (r, slot_out) in completions_buf[..chunk_len].iter_mut().enumerate() {
                ctx.graph.cancel_tick()?;
                let mut skip = false;
                for (slot, bound) in self.bound_prefix.iter().enumerate() {
                    if let Some(target_id) = bound {
                        if chunk.nodes[slot][r] != *target_id {
                            skip = true;
                            break;
                        }
                    }
                }
                if skip {
                    continue;
                }
                *slot_out = self.terminal.completions_with_guards(
                    ctx,
                    &guards,
                    chunk,
                    r,
                    self.prefix_hops,
                    0,
                    &self.tallies,
                );
            }
        }
        for (r, &completions) in completions_buf[..chunk_len].iter().enumerate() {
            if completions > 0 {
                self.target.record_chunk_count(chunk, r, completions)?;
            }
        }
        Ok(())
    }
}
