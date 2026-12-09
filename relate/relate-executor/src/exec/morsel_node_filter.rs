//! Prepared node filter checking static labels, optional `NodeMemo`, and
//! compiled [`PreparedBytecode`] (ADR-0720).

use relate_core::{NodeId, Result};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{PreparedBytecode, SelectionMask};
use crate::exec::kernels::memo::MemoState;
use crate::exec::kernels::program::{InternedLabels, NodeTarget};

/// Prepared node filter checking static labels and compiled [`PreparedBytecode`].
pub(crate) struct PreparedNodeFilter<'a> {
    pub(crate) labels: InternedLabels<'a>,
    pub(crate) bytecode: Option<PreparedBytecode<'a>>,
    memo: Option<MemoState<()>>,
}

impl<'a> PreparedNodeFilter<'a> {
    /// Prepare a filter for unique start/hub streams (no memoization: each
    /// candidate id is visited once, so batched `nodes.read_guard()` filtering
    /// avoids `MemoLive` atomic contention).
    pub(crate) fn prepare(ctx: ExecCtx<'_>, target: &'a NodeTarget<'a>) -> Result<Self> {
        Self::prepare_inner(ctx, target, false)
    }

    /// Prepare a filter when a compiled [`NodeTarget`] is present.
    pub(crate) fn optional(
        ctx: ExecCtx<'_>,
        target: Option<&'a NodeTarget<'a>>,
    ) -> Result<Option<Self>> {
        target.map(|t| Self::prepare(ctx, t)).transpose()
    }

    /// Prepare a filter for converging hop targets, enabling `NodeMemo` when
    /// `target` has no compiled bytecode so repeated arrivals hit the local
    /// memo and report PROFILE memo counters.
    pub(super) fn prepare_hop(ctx: ExecCtx<'_>, target: &'a NodeTarget<'a>) -> Result<Self> {
        Self::prepare_inner(ctx, target, true)
    }

    fn prepare_inner(
        ctx: ExecCtx<'_>,
        target: &'a NodeTarget<'a>,
        allow_memo: bool,
    ) -> Result<Self> {
        let labels = InternedLabels::resolve(ctx, target.pattern);
        let bytecode = target
            .bytecode
            .as_ref()
            .map(|code| code.prepare(ctx))
            .transpose()?;
        let memo = if allow_memo && target.bytecode.is_none() && !target.unfiltered() {
            Some(MemoState::new((), ctx.graph))
        } else {
            None
        };
        Ok(Self {
            labels,
            bytecode,
            memo,
        })
    }

    #[inline]
    pub(crate) fn filter_batch(
        &mut self,
        ctx: ExecCtx<'_>,
        nodes: &[NodeId],
        mask: &mut SelectionMask,
    ) -> Result<()> {
        if let Some(memo) = &mut self.memo {
            let graph = ctx.graph;
            for (i, &node) in nodes.iter().enumerate() {
                if mask.is_set(i) {
                    let admits =
                        memo.answer(graph, node, || Ok(self.labels.admits(graph, node)))?;
                    if !admits {
                        mask.clear(i);
                    }
                }
            }
            return Ok(());
        }
        self.labels.filter_batch(ctx.graph, nodes, mask);
        if let Some(bc) = &mut self.bytecode {
            if mask.count_ones(nodes.len()) > 0 {
                bc.eval_batch(ctx, nodes, mask)?;
            }
        }
        Ok(())
    }
}
