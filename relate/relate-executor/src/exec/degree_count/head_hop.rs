//! Head-hop and both-end degree-count plans for `k >= 2` chains (ADR-0739).
//!
//! Both plans fold `hops[0]` into an `O(1)` per-node weight on slot 1 via one
//! shared [`prove_head_hop`] helper, avoiding duplicate prologue checks and
//! double rel-type lookups.

use relate_ir::Direction;

use crate::ctx::ExecCtx;
use crate::overlay::ExecGraph;

use super::super::kernels::matcher::Chain;
use super::{intersect_type_ids, ProvenHop, TerminalHopCount};

/// Result of proving that `hops[0]` of a `k >= 2` chain can be folded into an
/// `O(1)` degree weight on slot 1, paired with the overlapping type IDs between
/// `hops[0]` and `hops[1..]` (`Vec::is_empty()` means completely disjoint).
struct HeadHopProof {
    head: ProvenHop,
    tail_overlap: Vec<u32>,
}

fn prove_head_hop(ctx: ExecCtx<'_>, chain: &Chain<'_>, min_hops: usize) -> Option<HeadHopProof> {
    if chain.hops.len() < min_hops {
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
    let mut tail_overlap = Vec::new();
    for hop in &chain.hops[1..] {
        let other = ctx.graph.rel_types_of(hop.rel);
        let ids: Vec<u32> = other.ids()?.collect();
        for tid in intersect_type_ids(&head.type_ids, &ids) {
            if !tail_overlap.contains(&tid) {
                tail_overlap.push(tid);
            }
        }
    }
    tail_overlap.sort_unstable();
    Some(HeadHopProof { head, tail_overlap })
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
        let terminal = TerminalHopCount::prove(ctx, chain)?;
        let HeadHopProof { head, tail_overlap } = prove_head_hop(ctx, chain, 3)?;
        if head.write_epoch != terminal.write_epoch() || !tail_overlap.is_empty() {
            return None;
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
        let HeadHopProof { head, tail_overlap } = prove_head_hop(ctx, chain, 2)?;
        if tail_overlap.is_empty() {
            return Some(Self {
                head,
                self_loop_overlap: None,
            });
        }
        // For 2-hop same-directed chains (`(a)-[r1]->(b)-[r2]->(c)` or both
        // incoming), `r1` and `r2` can collide only on a self-loop `b == c`.
        if chain.hops.len() == 2
            && chain.hops[0].traverse == chain.hops[1].traverse
            && !matches!(chain.hops[0].traverse, Direction::Both)
        {
            let self_loop_overlap = head.has_self_loops.then_some(tail_overlap);
            return Some(Self {
                head,
                self_loop_overlap,
            });
        }
        None
    }

    #[inline]
    pub(crate) fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        self.head.is_still_valid(graph)
    }
}
