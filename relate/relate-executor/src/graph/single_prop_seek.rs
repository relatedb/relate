//! Single-property point seek at the executor's graph read boundary (REL8-3697).
//! Fast paths for 1-label 1-property seeks avoiding map and string allocations.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};

use crate::group_key::GroupKey;

use super::index_postings::EqualityRoute;
use super::prop_store::StoreConsult;
use super::Graph;

/// Context for a single-label single-property equality point probe.
pub(in crate::graph) struct SinglePropProbe<'a> {
    pub(in crate::graph) label: &'a str,
    pub(in crate::graph) key: &'a str,
    pub(in crate::graph) value: &'a Value,
    pub(in crate::graph) route: EqualityRoute,
}

impl Graph {
    /// Single-property index lookup at `ts`, ascending and deduplicated: fast
    /// path for a 1-label 1-property point seek that avoids `BTreeMap`,
    /// `HashSet`, and `String` allocations when an index covers the pair.
    pub(in crate::graph) fn lookup_single_prop_indexed_at(
        &self,
        probe: SinglePropProbe<'_>,
        ts: u64,
        cap: Option<usize>,
        consult: StoreConsult,
    ) -> Option<Vec<NodeId>> {
        if probe.value.is_null() || matches!(probe.value, Value::Float(f) if f.is_nan()) {
            return Some(Vec::new());
        }

        let (Some(lid), Some(kid)) = (
            self.interner.label_id(probe.label),
            self.interner.key_id(probe.key),
        ) else {
            return Some(Vec::new());
        };

        match probe.route {
            EqualityRoute::Scan => {
                if consult == StoreConsult::Consult {
                    self.store_single_prop_equality(probe.label, probe.key, probe.value, ts, cap)
                } else {
                    None
                }
            }
            EqualityRoute::Postings => {
                if self.store_preempts_cold_pair(consult, (lid, kid), ts) {
                    if let Some(ids) = self.store_single_prop_equality(
                        probe.label,
                        probe.key,
                        probe.value,
                        ts,
                        cap,
                    ) {
                        return Some(ids);
                    }
                }
                let Some(gk) = GroupKey::for_property_index(probe.value) else {
                    return Some(Vec::new());
                };
                let lids = [lid];
                let kv = (kid, probe.value);
                let kvs = [kv];
                let mut walk = self.recheck_walk(Some((&lids[..], &kvs[..])), ts, cap);
                self.with_prop_pair(lid, kid, |st| {
                    for &id in st.postings.ids(&gk) {
                        if walk.visit(id).is_break() {
                            break;
                        }
                    }
                });
                Some(walk.finish())
            }
            EqualityRoute::Declared => {
                let lids = [lid];
                let kv = (kid, probe.value);
                let kvs = [kv];
                let mut walk = self.recheck_walk(Some((&lids[..], &kvs[..])), ts, cap);
                self.range_equality_each(lid, kid, probe.value, |id| walk.visit(id))?;
                Some(walk.finish())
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
        let probe = SinglePropProbe {
            label,
            key,
            value,
            route,
        };
        self.lookup_single_prop_indexed_at(probe, ts, cap, StoreConsult::Consult)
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
        } else {
            Self::postings_or_scan_route(std::slice::from_ref(value))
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
        let probe = SinglePropProbe {
            label,
            key,
            value,
            route,
        };
        if let Some(ids) = self.lookup_single_prop_indexed_at(probe, ts, cap, StoreConsult::Consult)
        {
            return ids;
        }
        self.node_candidates(
            &[label.to_string()],
            &BTreeMap::from([(key.to_string(), value.clone())]),
            ts,
            cap,
            StoreConsult::Bypass,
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
