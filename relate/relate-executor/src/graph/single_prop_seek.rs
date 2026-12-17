//! Single-property point seek at the executor's graph read boundary (REL8-3697).
//! Fast paths for 1-label 1-property seeks avoiding map and string allocations.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};

use crate::group_key::GroupKey;

use super::prop_store::StoreConsult;
use super::Graph;

impl Graph {
    /// Single-property index lookup at `ts`, ascending and deduplicated: fast
    /// path for a 1-label 1-property point seek that avoids `BTreeMap`,
    /// `HashSet`, and `String` allocations when an index covers the pair.
    pub(in crate::graph) fn lookup_single_prop_indexed_at(
        &self,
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

        if crate::group_key::identity_narrower_than_eq(value) {
            return None;
        }
        let gk = GroupKey::for_property_index(value)?;

        let mut walk = self.recheck_single_prop(lid, kid, value, ts, cap);

        if self.indexes.range_pairs.contains_key(&(lid, kid)) {
            self.range_equality_each(lid, kid, value, |id| walk.visit(id))?;
        } else {
            if consult == StoreConsult::Consult
                && !self.prop_pair_built((lid, kid))
                && self.serving_store(ts).is_some()
            {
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

            self.with_prop_pair(lid, kid, |st| {
                for &id in st.postings.ids(&gk) {
                    if walk.visit(id).is_break() {
                        break;
                    }
                }
            });
        }

        Some(walk.finish())
    }

    pub(crate) fn lookup_single_prop_upto_at(
        &self,
        label: &str,
        key: &str,
        value: &Value,
        ts: u64,
        cap: Option<usize>,
    ) -> Vec<NodeId> {
        if let Some(ids) =
            self.lookup_single_prop_indexed_at(label, key, value, ts, cap, StoreConsult::Consult)
        {
            return ids;
        }
        self.node_candidates(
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
