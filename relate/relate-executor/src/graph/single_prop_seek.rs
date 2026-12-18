//! Single-property point seek at the executor's graph read boundary (REL8-3697).
//! Fast paths for 1-label 1-property seeks avoiding map and string allocations.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};
use relate_names::{LabelId, PropKeyId};

use crate::group_key::GroupKey;

use super::index_postings::EqualityRoute;
use super::prop_store::StoreConsult;
use super::recheck::RecheckWalk;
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
        let Some(gk) = GroupKey::for_equality_probe(probe.value) else {
            return Some(Vec::new());
        };

        let (Some(lid), Some(kid)) = (
            self.interner.label_id(probe.label),
            self.interner.key_id(probe.key),
        ) else {
            return Some(Vec::new());
        };

        match probe.route {
            EqualityRoute::Scan => {
                if consult == StoreConsult::Consult {
                    self.prop_store_equality(
                        &[probe.label],
                        probe.key,
                        std::slice::from_ref(probe.value),
                        ts,
                        cap,
                    )
                } else {
                    None
                }
            }
            EqualityRoute::Postings => {
                if self.store_preempts_cold_pair(consult, (lid, kid), ts) {
                    if let Some(ids) = self.prop_store_equality(
                        &[probe.label],
                        probe.key,
                        std::slice::from_ref(probe.value),
                        ts,
                        cap,
                    ) {
                        return Some(ids);
                    }
                }
                self.recheck_pair(lid, kid, probe.value, ts, cap, |walk| {
                    self.postings_equality_each(lid, kid, &gk, |id| walk.visit(id));
                    Some(())
                })
            }
            EqualityRoute::Declared => self.recheck_pair(lid, kid, probe.value, ts, cap, |walk| {
                self.range_equality_each(lid, kid, probe.value, |id| walk.visit(id))
            }),
        }
    }

    /// Drive a stack-borrowed [`RecheckWalk`] over a single `(lid, kid) = value`
    /// candidate stream, returning `None` if the stream declines to serve.
    fn recheck_pair(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        value: &Value,
        ts: u64,
        cap: Option<usize>,
        drive: impl FnOnce(&mut RecheckWalk<'_, '_>) -> Option<()>,
    ) -> Option<Vec<NodeId>> {
        let lids = [lid];
        let kvs = [(kid, value)];
        let mut walk = RecheckWalk::borrowed(self, &lids, &kvs, ts, cap);
        drive(&mut walk)?;
        Some(walk.finish())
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
        if let (Some(lid), Some(kid)) = (self.interner.label_id(label), self.interner.key_id(key)) {
            if self.range_serves_pair(lid, kid) {
                return EqualityRoute::Declared;
            }
        }
        Self::postings_or_scan_route(std::slice::from_ref(value))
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
