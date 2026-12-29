//! RETURN-time refresh of entity snapshots (ADR-0170).
//!
//! A returned value may hold node, relationship or path snapshots taken
//! before later writes in the statement; RETURN replaces them with the
//! current state. One copy-on-write walk does it: a list or map with nothing
//! to refresh comes back as the same shared payload, and a container that
//! holds entities is rebuilt with only its changed children replaced. Within
//! one projection each shared payload is walked once, however many rows
//! carry it.

use std::collections::HashMap;
use std::sync::Arc;

use relate_core::{NodeId, Path, Result, Value};

use super::ExecGraph;

/// Refresh results of one projection, keyed by list/map payload address.
///
/// Each entry holds the original payload, so its address cannot be reused by
/// a new allocation while the cache lives. Entries are valid only while the
/// graph state is fixed: one cache serves one projection, whose expressions
/// never write.
///
/// The cache also carries the batch's whole-node reads ([`Self::prefetch_nodes`]):
/// with a store serving the statement, one `nodes_batch` for every node id
/// the batch returns, so the per-value walk reads a refreshed node instead of
/// a whole-node read per row. Store-off declines the prefetch — the compact
/// records answer the per-row read directly.
#[derive(Default)]
pub(crate) struct MaterializeCache {
    seen: HashMap<usize, (Value, Option<Value>)>,
    /// The batch's refreshed nodes by id. `nodes_ready` tells an absent id
    /// (the store has no entry — keep the value) from an unprefetched batch
    /// (fall back to a single-id read).
    nodes: HashMap<NodeId, Value>,
    nodes_ready: bool,
    #[cfg(test)]
    walked: usize,
}

impl MaterializeCache {
    /// `walk`'s result for `payload` (the payload of `v`), walking it only on
    /// first sight. A payload that `v` alone holds cannot be met again, so it
    /// is walked without an entry.
    fn memo<T>(
        &mut self,
        payload: &Arc<T>,
        v: &Value,
        walk: impl FnOnce(&mut Self) -> Result<Option<Value>>,
    ) -> Result<Option<Value>> {
        let key = relate_core::shared_payload_key(payload);
        if let Some(key) = key {
            if let Some((_, out)) = self.seen.get(&key) {
                return Ok(out.clone());
            }
        }
        #[cfg(test)]
        {
            self.walked += 1;
        }
        let out = walk(self)?;
        if let Some(key) = key {
            self.seen.insert(key, (v.clone(), out.clone()));
        }
        Ok(out)
    }

    /// List and map payloads whose children this cache walked.
    #[cfg(test)]
    pub(super) fn walked(&self) -> usize {
        self.walked
    }

    /// Whether the batch prefetch applies to this statement: an attached
    /// store serves it, so one whole-node batch read replaces the per-row
    /// refresh. Without a store the compact records answer the per-row read
    /// directly, and a batch map would only add its buffer to the same reads
    /// — the store-off arm keeps the plain per-row refresh. One policy for
    /// the prefetch and the id collection the callers run for it.
    pub(crate) fn prefetch_applies(graph: &ExecGraph<'_>) -> bool {
        graph.resolved_store().is_some()
    }

    /// Refresh every node in `ids` with one whole-node batch read
    /// ([`ExecGraph::nodes_batch`]), so the projection's per-value walk reads
    /// the refreshed node from the cache instead of a whole-node read per
    /// row. An id the store does not answer keeps its original value (absent
    /// from the map). One prefetch serves the batch; a later batch
    /// re-prefetches. Store-off declines — [`Self::prefetch_applies`].
    pub(crate) fn prefetch_nodes(&mut self, graph: &ExecGraph<'_>, ids: &[NodeId]) -> Result<()> {
        self.nodes_ready = false;
        self.nodes.clear();
        if ids.is_empty() || !Self::prefetch_applies(graph) {
            return Ok(());
        }
        let nodes = graph.nodes_batch(ids)?;
        for (id, node) in ids.iter().zip(nodes) {
            if let Some(node) = node {
                self.nodes.insert(*id, Value::from_node(node));
            }
        }
        self.nodes_ready = true;
        Ok(())
    }

    /// The refreshed node at `id`, or `None` when no refreshed value exists
    /// (the walk keeps the original): the prefetched batch's node, else the
    /// plain per-row node read the store-free engine runs.
    fn refreshed_node(&self, graph: &ExecGraph<'_>, id: NodeId) -> Result<Option<Value>> {
        if self.nodes_ready {
            return Ok(self.nodes.get(&id).cloned());
        }
        Ok(graph.node(id).map(Value::from_node))
    }
}

impl MaterializeCache {
    /// The node ids a value's payload holds, in pre-order — the ids a
    /// projection's batch prefetches with one whole-node read. A shared list
    /// or map is walked; the container is not rebuilt, so the walk only
    /// collects.
    pub(crate) fn collect_node_ids(v: &Value, out: &mut Vec<NodeId>) {
        match v {
            Value::Node(n) => out.push(n.id),
            Value::Path(p) => out.extend(p.nodes.iter().map(|n| n.id)),
            Value::List(xs) => {
                for x in xs.iter() {
                    Self::collect_node_ids(x, out);
                }
            }
            Value::Map(m) => {
                for x in m.values() {
                    Self::collect_node_ids(x, out);
                }
            }
            _ => {}
        }
    }
}

impl ExecGraph<'_> {
    /// Refresh the entity snapshots in `v`, walking each shared list or map
    /// payload at most once per `cache`. Lists and maps that hold no entity
    /// come back as the same shared payload (ADR-0170); only containers that
    /// hold an entity are rebuilt.
    pub(crate) fn materialize_cached(
        &self,
        v: Value,
        cache: &mut MaterializeCache,
    ) -> Result<Value> {
        Ok(self.refreshed(&v, cache)?.unwrap_or(v))
    }

    /// Copy-on-write refresh of `v`: `None` when nothing beneath `v` needs
    /// refreshing, so the caller keeps `v` and its shared payload; otherwise
    /// the rebuilt value.
    fn refreshed(&self, v: &Value, cache: &mut MaterializeCache) -> Result<Option<Value>> {
        Ok(match v {
            Value::Node(n) => cache.refreshed_node(self, n.id)?,
            Value::Relationship(r) => self.rel(r.id).map(Value::from_relationship),
            Value::Path(p) => Some(Value::from_path(Path {
                nodes: p
                    .nodes
                    .iter()
                    .map(|n| self.node(n.id).unwrap_or_else(|| n.clone()))
                    .collect(),
                rels: p
                    .rels
                    .iter()
                    .map(|r| self.rel(r.id).unwrap_or_else(|| r.clone()))
                    .collect(),
            })),
            Value::List(xs) => cache.memo(xs, v, |cache| {
                Ok(self
                    .refreshed_values(xs.iter(), cache)?
                    .map(|ys| Value::List(ys.into())))
            })?,
            Value::Map(m) => cache.memo(m, v, |cache| {
                Ok(self
                    .refreshed_values(m.values(), cache)?
                    .map(|ys| Value::Map(Arc::new(m.keys().cloned().zip(ys).collect()))))
            })?,
            Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::String(_)
            | Value::Bytes(_)
            | Value::Temporal(_)
            | Value::Point(_)
            | Value::Uuid(_)
            | Value::Vector { .. } => None,
        })
    }

    /// Copy-on-write refresh of a container's children: `None` when no child
    /// changed; otherwise every child in order, the changed ones replaced and
    /// the rest cloned (an `Arc` bump for shared payloads).
    fn refreshed_values<'v>(
        &self,
        values: impl ExactSizeIterator<Item = &'v Value> + Clone,
        cache: &mut MaterializeCache,
    ) -> Result<Option<Vec<Value>>> {
        let mut out: Option<Vec<Value>> = None;
        for (i, x) in values.clone().enumerate() {
            let fresh = self.refreshed(x, cache)?;
            if fresh.is_some() && out.is_none() {
                let mut ys = Vec::with_capacity(values.len());
                ys.extend(values.clone().take(i).cloned());
                out = Some(ys);
            }
            if let Some(ys) = out.as_mut() {
                ys.push(fresh.unwrap_or_else(|| x.clone()));
            }
        }
        Ok(out)
    }
}
