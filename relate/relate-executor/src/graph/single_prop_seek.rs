//! Single-property point seek at the executor's graph read boundary (REL8-3697).
//! Fast paths for 1-label 1-property seeks avoiding map and string allocations.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};

use crate::group_key::GroupKey;

use super::index_postings::EqualityRoute;
use super::prop_store::StoreConsult;
use super::Graph;

impl Graph {
    /// Single-property index lookup at `ts`, ascending and deduplicated: fast
    /// path for a 1-label 1-property point seek that avoids `BTreeMap`,
    /// `HashSet`, and `String` allocations when an index covers the pair.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::graph) fn lookup_single_prop_indexed_at(
        &self,
        route: EqualityRoute,
        label: &str,
        key: &str,
        value: &Value,
        ts: u64,
        cap: Option<usize>,
        consult: StoreConsult,
    ) -> Option<Vec<NodeId>> {
        if value.is_null() || matches!(value, Value::Float(f) if f.is_nan()) {
            return Some(Vec::new());
        }

        let (Some(lid), Some(kid)) = (self.interner.label_id(label), self.interner.key_id(key))
        else {
            return Some(Vec::new());
        };

        match route {
            EqualityRoute::Declared => {
                let lids = [lid];
                let kv = (kid, value);
                let kvs = [kv];
                let mut walk = self.recheck_walk(Some((&lids, &kvs)), ts, cap);
                self.range_equality_each(lid, kid, value, |id| walk.visit(id))?;
                Some(walk.finish())
            }
            EqualityRoute::Postings => {
                if self.store_preempts_cold_pair(consult, (lid, kid), ts) {
                    if let Some(ids) = self.prop_store_equality(
                        &[label.to_string()],
                        key,
                        std::slice::from_ref(value),
                        ts,
                        cap,
                    ) {
                        return Some(ids);
                    }
                }

                let gk = match GroupKey::for_property_index(value) {
                    Some(gk) => gk,
                    None => return Some(Vec::new()),
                };

                let lids = [lid];
                let kv = (kid, value);
                let kvs = [kv];
                let mut walk = self.recheck_walk(Some((&lids, &kvs)), ts, cap);
                self.with_prop_pair(lid, kid, |st| {
                    for &id in st.postings.ids(&gk) {
                        if walk.visit(id).is_break() {
                            break;
                        }
                    }
                });
                Some(walk.finish())
            }
            EqualityRoute::Scan => {
                if consult == StoreConsult::Consult {
                    self.prop_store_equality(
                        &[label.to_string()],
                        key,
                        std::slice::from_ref(value),
                        ts,
                        cap,
                    )
                } else {
                    None
                }
            }
        }
    }

    /// The single-property equality serve shared by capped and uncapped seeks
    /// ([`Self::lookup_equality_seek`], [`Self::lookup_equality_upto`]).
    pub(in crate::graph) fn serve_single_prop_equality(
        &self,
        route: EqualityRoute,
        label: &str,
        key: &str,
        value: &Value,
        ts: u64,
        cap: Option<usize>,
    ) -> Option<Vec<NodeId>> {
        self.lookup_single_prop_indexed_at(route, label, key, value, ts, cap, StoreConsult::Consult)
    }

    /// Route for a 1-label 1-property point seek, avoiding allocations.
    pub(in crate::graph) fn single_prop_equality_route(
        &self,
        label: &str,
        key: &str,
        value: &Value,
    ) -> EqualityRoute {
        let (Some(lid), Some(kid)) = (self.interner.label_id(label), self.interner.key_id(key))
        else {
            return EqualityRoute::Scan;
        };
        if self.indexes.range_pairs.contains_key(&(lid, kid)) {
            EqualityRoute::Declared
        } else if !crate::group_key::identity_narrower_than_eq(value) {
            EqualityRoute::Postings
        } else {
            EqualityRoute::Scan
        }
    }

    pub(crate) fn lookup_single_prop_upto_at(
        &self,
        label: &str,
        key: &str,
        value: &Value,
        ts: u64,
        cap: Option<usize>,
    ) -> Vec<NodeId> {
        let route = self.single_prop_equality_route(label, key, value);
        if let Some(ids) = self.lookup_single_prop_indexed_at(
            route,
            label,
            key,
            value,
            ts,
            cap,
            StoreConsult::Consult,
        ) {
            return ids;
        }
        self.lookup_nodes_at_with(
            &[label.to_string()],
            &BTreeMap::from([(key.to_string(), value.clone())]),
            ts,
            cap,
            StoreConsult::Consult,
        )
        .expect("one label and one property never take node_candidates' both-empty arm")
    }

    pub(crate) fn lookup_single_prop_at(
        &self,
        label: &str,
        key: &str,
        value: &Value,
        ts: u64,
    ) -> Vec<NodeId> {
        self.lookup_single_prop_upto_at(label, key, value, ts, None)
    }
}
