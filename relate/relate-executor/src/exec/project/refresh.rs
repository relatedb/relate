//! The projection's payload-inflation policy: identity, a materializing
//! refresh through the projection's one cache, or — over a feed that still
//! writes entity state (ADR-0859) — the deferral of either until the feed
//! is spent, with the batch's whole-node prefetch.

use relate_core::{Result, Value};
use relate_ir::Expr;

use crate::exec::classification::ProjectionClass;
use crate::exec::stream::Settle;
use crate::overlay::{ExecGraph, MaterializeCache};
use crate::row::Row;

/// The projection's payload-inflation policy: identity, a materializing
/// refresh through the projection's one cache, or — over a feed that still
/// writes entity state (ADR-0859) — the deferral of either until the feed
/// is spent. One value carries both the per-value policy and what the
/// post-projection row sweep does, so the two cannot disagree.
pub(crate) enum Refresh<'a> {
    Identity,
    Materialize(&'a mut MaterializeCache),
    /// Values land as they are; the sweep settles the rows once every
    /// pending write has run, then inflates them when the deferred policy
    /// materializes.
    Deferred {
        settle: Settle<'a>,
        cache: Option<&'a mut MaterializeCache>,
    },
}

impl<'a> Refresh<'a> {
    /// Defer the policy when the feed owes its rows a settle
    /// ([`RowStream::settle_due`]): the values a pending write still
    /// changes are refreshed once, after the feed is spent.
    pub(super) fn defer_for(&mut self, settle: Settle<'a>) {
        if !settle.is_due() {
            return;
        }
        let cache = match std::mem::replace(self, Refresh::Identity) {
            Refresh::Identity => None,
            Refresh::Materialize(cache) => Some(cache),
            Refresh::Deferred { cache, .. } => cache,
        };
        *self = Refresh::Deferred { settle, cache };
    }

    /// The policy applied to one value.
    pub(super) fn apply(&mut self, graph: &ExecGraph<'_>, value: Value) -> Result<Value> {
        match self {
            Refresh::Identity | Refresh::Deferred { .. } => Ok(value),
            Refresh::Materialize(cache) => graph.materialize_cached(value, cache),
        }
    }

    /// One whole-node read for every node a batch outputs, so the per-value
    /// [`Self::apply`] reads a refreshed node rather than a single-id read per
    /// row. Only a bare `Variable` item (`RETURN n`) emits a node; a `var.key`
    /// or scalar item emits none. The deferred sweep reads its landed rows once
    /// ([`Self::rows`]).
    pub(crate) fn prefetch_batch(
        &mut self,
        graph: &ExecGraph<'_>,
        class: &ProjectionClass<'_>,
        rows: &[Row],
    ) -> Result<()> {
        let Refresh::Materialize(cache) = self else {
            return Ok(());
        };
        if !MaterializeCache::prefetch_applies(graph) {
            return Ok(());
        }
        let mut ids = Vec::new();
        for row in rows {
            for (_, slot) in class.value_items() {
                if let Expr::Variable(var) = slot.expr() {
                    if let Some(Value::Node(node)) = row.get_name(var) {
                        ids.push(node.id);
                    }
                }
            }
        }
        cache.prefetch_nodes(graph, &ids)
    }

    /// What a landing still owes its rows once the feed is spent: the
    /// deferred sweep, nothing for a policy applied per value.
    pub(super) fn after_landing(&mut self, graph: &ExecGraph<'_>, rows: &mut [Row]) -> Result<()> {
        if matches!(self, Refresh::Deferred { .. }) {
            self.rows(graph, rows)?;
        }
        Ok(())
    }

    /// The post-projection sweep: refresh every visible column of every row.
    /// The parked `__ord*` sort keys keep the values the group or sink
    /// produced — they are compared, not returned, so they are not inflation
    /// surface. A deferred policy first re-reads the rows' bound entities.
    pub(super) fn rows(&mut self, graph: &ExecGraph<'_>, rows: &mut [Row]) -> Result<()> {
        let cache = match self {
            Refresh::Identity => return Ok(()),
            Refresh::Materialize(cache) => cache,
            Refresh::Deferred { settle, cache } => {
                settle.rows(rows);
                match cache {
                    Some(cache) => cache,
                    None => return Ok(()),
                }
            }
        };
        // One whole-node read for every node the sweep will refresh (the batch
        // of `RETURN n`), so the per-value walk reads a refreshed node instead
        // of a whole-node read per row. The sweep is the attached store's
        // capability: with no store serving the statement the per-value walk
        // reads the compact node directly, so the id collection would only
        // allocate a buffer for the same reads.
        if MaterializeCache::prefetch_applies(graph) {
            let mut ids = Vec::new();
            for row in rows.iter() {
                for (key, value) in row.iter() {
                    if !graph.is_internal_key(key) {
                        MaterializeCache::collect_node_ids(value, &mut ids);
                    }
                }
            }
            cache.prefetch_nodes(graph, &ids)?;
        }
        for row in rows {
            for (key, value) in row.iter_mut() {
                if !graph.is_internal_key(key) {
                    let taken = std::mem::replace(value, Value::Null);
                    *value = graph.materialize_cached(taken, cache)?;
                }
            }
        }
        Ok(())
    }
}
