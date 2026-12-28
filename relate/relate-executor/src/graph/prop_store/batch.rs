//! The whole-node batch read (ADR-0726): the compact records materialized
//! under one read guard with the attached store's carried cells merged over
//! every served row, so `RETURN n` / `properties(n)` / `keys(n)` see one
//! whole node without a point read per node.

use std::collections::HashSet;

use relate_core::{Node, NodeId, PropertyMap, Result};

use super::records::live_at;
use super::*;

impl Graph {
    /// The whole-node batch read (ADR-0726 requirement 1): the compact
    /// records' materialization with the attached store's carried cells
    /// merged over each served row, so `RETURN n` / `properties(n)` /
    /// `keys(n)` see one row without a point read per node.
    pub(crate) fn nodes_batch(&self, ts: u64, ids: &[NodeId]) -> Result<Vec<Option<Node>>> {
        let Some(store) = self.serving_store(ts) else {
            return Ok(self.compact_nodes(ts, ids));
        };
        // The lean path: the store builds each carried-key map straight from
        // its typed columns, with its carried names resolved once at load. A
        // row whose compact record kept only residual keys (the loader
        // stripped the carried ones) materializes from its stub, so the
        // stripped property map is never built just to be replaced. The path
        // declines when a delta exists, and the `read_rows` merge below
        // answers that.
        if let Some(maps) = store.node_maps(ts, ids)? {
            let guard = self.nodes.read_guard();
            let nodes = ids
                .iter()
                .zip(maps)
                .map(|(&id, map)| {
                    let live = live_at(&guard, id, ts)?;
                    Some(match map {
                        Some(map) => {
                            let base = if live.props.len() == 0 {
                                live.stub(id, &self.interner)
                            } else {
                                live.to_node(id, &self.interner)
                            };
                            self.node_with_carried(&base, map)
                        }
                        None => live.to_node(id, &self.interner),
                    })
                })
                .collect();
            drop(guard);
            return Ok(nodes);
        }
        let mut nodes = self.compact_nodes(ts, ids);
        let kids = store.keys();
        if kids.is_empty() {
            return Ok(nodes);
        }
        // The carried key names and their membership set are resolved once
        // for the batch, never once per row.
        let carried: Vec<Arc<str>> = kids
            .iter()
            .map(|&kid| self.interner.key_name_arc(kid))
            .collect();
        let carried_set: HashSet<&str> = carried.iter().map(|name| &**name).collect();
        let rows = store.read_rows(ts, ids, &kids)?;
        for (slot, row) in rows.into_iter().enumerate() {
            if !row.served {
                continue;
            }
            if let Some(node) = nodes[slot].as_mut() {
                *node = self.merge_carried_cells(node, &carried, &carried_set, row.values);
            }
        }
        Ok(nodes)
    }

    /// Each row's residual property-key count — the compact record's keys
    /// the attached store does not carry — aligned to `ids`, read under one
    /// read guard. The key-count fold (`size(keys(var))`) adds the store's
    /// carried non-null cells to these: the two halves are exactly the key
    /// set the whole-node read ([`Self::nodes_batch`]) merges, since the
    /// loader strips the carried keys and an unstripped record's carried
    /// key is the store's own copy, never a second key. `None` when a row
    /// has no live record — a decline for the caller, never a fabricated
    /// zero.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    pub(crate) fn residual_key_counts(
        &self,
        ts: u64,
        ids: &[NodeId],
        store: &dyn PropStore,
    ) -> Option<Vec<u32>> {
        let carried: HashSet<u32> = store.keys().iter().map(|kid| kid.raw()).collect();
        let guard = self.nodes.read_guard();
        ids.iter()
            .map(|&id| {
                let live = live_at(&guard, id, ts)?;
                u32::try_from(
                    live.props
                        .iter()
                        .filter(|(kid, _)| !carried.contains(&kid.raw()))
                        .count(),
                )
                .ok()
            })
            .collect()
    }

    /// The compact records, materialized under one read guard rather than one
    /// guard per id — the no-store and `read_rows` fallback arms of
    /// [`Self::nodes_batch`].
    fn compact_nodes(&self, ts: u64, ids: &[NodeId]) -> Vec<Option<Node>> {
        let guard = self.nodes.read_guard();
        ids.iter()
            .map(|&id| live_at(&guard, id, ts).map(|live| live.to_node(id, &self.interner)))
            .collect()
    }

    /// The whole-node fast path's merge: the store's carried-key map laid over
    /// the compact residual record. On the pristine snapshot the loader
    /// stripped every carried key from the compact record, so the residual
    /// holds only keys the store does not carry and a plain append (carried
    /// last, so it wins) is the exact merge. The delta path keeps
    /// [`Self::merge_carried_cells`], whose carried-set exclusion removes a
    /// stale compact value for a carried key the overlay made absent.
    fn node_with_carried(&self, node: &Node, carried: PropertyMap) -> Node {
        if node.properties().is_empty() {
            return Node::new(
                node.id,
                Arc::clone(node.labels_arc()),
                PropertyMap::share(carried),
            );
        }
        let mut entries: Vec<(String, Value)> =
            Vec::with_capacity(node.properties().len() + carried.len());
        entries.extend(
            node.properties()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        entries.extend(
            carried
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        Node::new(
            node.id,
            Arc::clone(node.labels_arc()),
            PropertyMap::share(PropertyMap::from_entries(entries)),
        )
    }

    /// One node with the store's carried cells merged over its compact
    /// property map: a present cell overrides, an absent one removes (the
    /// row state, not a patch). The carried names and their membership set
    /// arrive pre-resolved for the batch, and the merged map is built in one
    /// [`PropertyMap::from_entries`] pass — the compact record's entries
    /// without the carried keys, then the present carried cells — so no
    /// per-key `insert` search, `carried` rebuild or reallocation remains.
    fn merge_carried_cells(
        &self,
        node: &Node,
        carried: &[Arc<str>],
        carried_set: &HashSet<&str>,
        values: Vec<Option<Value>>,
    ) -> Node {
        let mut entries: Vec<(String, Value)> =
            Vec::with_capacity(node.properties().len() + carried.len());
        for (key, value) in node.properties().iter() {
            if !carried_set.contains(key.as_str()) {
                entries.push((key.clone(), value.clone()));
            }
        }
        for (name, value) in carried.iter().zip(values) {
            if let Some(value) = value {
                entries.push((String::from(&**name), value));
            }
        }
        Node::new(
            node.id,
            Arc::clone(node.labels_arc()),
            PropertyMap::share(PropertyMap::from_entries(entries)),
        )
    }

    /// The full logical node at `ts` — the compact record with the attached
    /// store's carried cells merged over every served row. The export path's
    /// whole-row read; `Err` is a store decode failure.
    pub(crate) fn node_full(&self, id: NodeId, ts: u64) -> Result<Option<Node>> {
        Ok(self
            .nodes_batch(ts, std::slice::from_ref(&id))?
            .into_iter()
            .next()
            .flatten())
    }

    /// Merge the attached store's carried cells for `id` into a restored row's
    /// compact record, materializing the promoted keys the loader stripped
    /// (ADR-1065). A present cell fills the key; an absent one leaves it
    /// absent. Called only for a row that predates the store's lifetime — a row
    /// a write authored already carries its full state, so no cell can shadow a
    /// write this store never saw.
    pub(in crate::graph) fn merge_store_cells(&self, id: NodeId, live: &mut LiveNode) {
        let ts = self.read_ts();
        let Some(store) = self.serving_store_handle(ts) else {
            return;
        };
        let kids = store.keys();
        if kids.is_empty() {
            return;
        }
        let rows = store
            .read_rows(ts, std::slice::from_ref(&id), &kids)
            .expect("the attached store's base snapshot answers a restored row");
        let Some(RowRead {
            served: true,
            values,
        }) = rows.into_iter().next()
        else {
            return;
        };
        for (&kid, value) in kids.iter().zip(values) {
            if let Some(value) = value {
                live.props.set(kid, value);
            }
        }
    }
}
