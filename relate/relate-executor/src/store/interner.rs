//! The token dictionaries behind label, relationship-type and property-key
//! ids (ADR-0033, ADR-0900), and their plan-time [`TokenResolver`] seam
//! (ADR-0541). Each kind has its own dictionary — its own dense id space and
//! its own lock-free id→name reads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use relate_names::{LabelId, PropKeyId, RelTypeId};

use crate::hash_seed::FxBuildHasher;

use super::token_dict::TokenDict;

#[derive(Debug, Default)]
pub(crate) struct Interner {
    /// The label dictionary: dense `LabelId`s, lock-free id→name reads.
    labels: TokenDict<LabelId>,
    /// The relationship-type dictionary: dense `RelTypeId`s, lock-free
    /// id→name reads. A separate id space from labels and property keys
    /// (ADR-0900).
    rel_types: TokenDict<RelTypeId>,
    /// The property-key dictionary: dense `PropKeyId`s, lock-free id→name
    /// reads. A separate id space from labels and rel types (ADR-0900).
    keys: TokenDict<PropKeyId>,
    /// The label-vec cache's own bytes: one label-vec copy per distinct
    /// label-id list. One counter, so the store's enforced logical-size
    /// account sees the cache too.
    bytes: AtomicU64,
    /// One label vector per distinct label-id list. Walk stubs clone the
    /// `Arc` instead of rebuilding the strings. Keyed by engine label ids,
    /// never client-chosen, so the id policy's keyless FxHash applies and
    /// SipHash buys no attack resistance a client could exercise (ADR-0355).
    label_vecs: DashMap<Vec<LabelId>, Arc<Vec<String>>, FxBuildHasher>,
}

#[cfg(test)]
thread_local! {
    /// `Interner::key_id` calls on this thread — test-only, read through
    /// [`take_get_id_calls`].
    static GET_ID_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Returns and resets this thread's `Interner::key_id` call count.
#[cfg(test)]
pub(crate) fn take_get_id_calls() -> u64 {
    GET_ID_CALLS.with(|c| c.replace(0))
}

impl relate_names::TokenResolver for Interner {
    fn resolve_label(&self, name: &str) -> relate_names::Token<LabelId> {
        match self.label_id(name) {
            Some(id) => relate_names::Token::Id(id),
            None => relate_names::Token::Absent,
        }
    }

    fn resolve_rel_type(&self, name: &str) -> relate_names::Token<RelTypeId> {
        match self.rel_type_id(name) {
            Some(id) => relate_names::Token::Id(id),
            None => relate_names::Token::Absent,
        }
    }

    fn resolve_key(&self, name: &str) -> relate_names::Token<PropKeyId> {
        match self.key_id(name) {
            Some(id) => relate_names::Token::Id(id),
            None => relate_names::Token::Absent,
        }
    }
}

impl Interner {
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
            + self.labels.bytes()
            + self.rel_types.bytes()
            + self.keys.bytes()
    }

    /// The id of `name` in the label dictionary, minting it on first sight.
    pub(crate) fn intern_label(&self, name: &str) -> LabelId {
        self.labels.intern(name)
    }

    /// The label id of `name`, when some node has carried it.
    pub(crate) fn label_id(&self, name: &str) -> Option<LabelId> {
        #[cfg(test)]
        GET_ID_CALLS.with(|c| c.set(c.get() + 1));
        self.labels.get_id(name)
    }

    /// The text of label `id`: borrowed, no `Arc` clone.
    pub(crate) fn label_name(&self, id: LabelId) -> &str {
        self.labels.name(id)
    }

    /// The id of `name` in the relationship-type dictionary, minting it on
    /// first sight.
    pub(crate) fn intern_rel_type(&self, name: &str) -> RelTypeId {
        self.rel_types.intern(name)
    }

    /// The relationship-type id of `name`, when some rel has carried it.
    pub(crate) fn rel_type_id(&self, name: &str) -> Option<RelTypeId> {
        #[cfg(test)]
        GET_ID_CALLS.with(|c| c.set(c.get() + 1));
        self.rel_types.get_id(name)
    }

    /// The text of relationship-type `id`: borrowed, no `Arc` clone.
    pub(crate) fn rel_type_name(&self, id: RelTypeId) -> &str {
        self.rel_types.name(id)
    }

    /// The shared spelling of relationship-type `id` — one refcount bump
    /// (the live record keeps its type spelling beside the id).
    pub(crate) fn rel_type_name_arc(&self, id: RelTypeId) -> Arc<str> {
        self.rel_types.name_arc(id)
    }

    /// The id of `name` in the property-key dictionary, minting it on first
    /// sight.
    pub(crate) fn intern_key(&self, name: &str) -> PropKeyId {
        self.keys.intern(name)
    }

    /// The property-key id of `name`, when some entity has carried it.
    pub(crate) fn key_id(&self, name: &str) -> Option<PropKeyId> {
        #[cfg(test)]
        GET_ID_CALLS.with(|c| c.set(c.get() + 1));
        self.keys.get_id(name)
    }

    /// The text of property-key `id`: borrowed, no `Arc` clone.
    pub(crate) fn key_name(&self, id: PropKeyId) -> &str {
        self.keys.name(id)
    }

    /// The shared spelling of property-key `id` — one refcount bump (the
    /// restore name cache keeps the spelling beside the id).
    pub(crate) fn key_name_arc(&self, id: PropKeyId) -> Arc<str> {
        self.keys.name_arc(id)
    }

    /// Distinct interned strings — the census harness's key count.
    #[cfg(feature = "research")]
    pub(crate) fn key_count(&self) -> usize {
        self.keys.len() + self.labels.len() + self.rel_types.len()
    }

    /// The label strings for `ids`, in id order — the interner's one
    /// id→text conversion, which the stub cache and full materialization
    /// both read.
    pub(crate) fn label_strings(&self, ids: &[LabelId]) -> Vec<String> {
        ids.iter()
            .map(|id| String::from(self.label_name(*id)))
            .collect()
    }

    /// The label strings for `ids`, shared with every other stub of the
    /// same label list.
    pub(crate) fn cached_labels(&self, ids: &[LabelId]) -> Arc<Vec<String>> {
        if let Some(hit) = self.label_vecs.get(ids) {
            return Arc::clone(hit.value());
        }
        match self.label_vecs.entry(ids.to_vec()) {
            // A racer that lost the entry decision never builds the vector:
            // the losing path only clones the winner's `Arc`.
            dashmap::mapref::entry::Entry::Occupied(entry) => Arc::clone(entry.get()),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let labels = Arc::new(self.label_strings(ids));
                let string_bytes = labels.iter().map(|label| label.len() as u64).sum();
                self.bytes.fetch_add(
                    crate::memory::label_vec_cache_bytes(ids.len(), string_bytes),
                    Ordering::Relaxed,
                );
                entry.insert(Arc::clone(&labels));
                labels
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_dictionary_roundtrip() {
        let i = Interner::default();
        let a = i.intern_key("since");
        let b = i.intern_key("since");
        assert_eq!(a, b);
        assert_eq!(i.key_name(a), "since");
        assert_eq!(i.key_id("other"), None);
    }

    #[test]
    fn resolver_matches_interner_ids() {
        use relate_names::{Token, TokenResolver};
        let i = Interner::default();
        // Each kind resolves against its own dictionary (ADR-0900).
        for name in ["since", "age"] {
            let id = i.intern_key(name);
            assert_eq!(i.resolve_key(name), Token::Id(id));
        }
        let knows = i.intern_rel_type("KNOWS");
        assert_eq!(i.resolve_rel_type("KNOWS"), Token::Id(knows));
        let person = i.intern_label("Person");
        assert_eq!(i.resolve_label("Person"), Token::Id(person));
        for name in ["Absent", "MISSING", "nokey"] {
            assert_eq!(i.resolve_key(name), Token::Absent);
            assert_eq!(i.resolve_rel_type(name), Token::Absent);
            assert_eq!(i.resolve_label(name), Token::Absent);
        }
    }

    /// The key dictionary numbers dense from 0, and a key and a label
    /// spelled the same hold independent ids: the two dictionaries are
    /// separate, so label 0 and key 0 may name different tokens.
    #[test]
    fn label_and_key_dictionaries_are_independent() {
        let i = Interner::default();
        let label = i.intern_label("Shared");
        assert_eq!(label.raw(), 0, "the first label interned is id 0");
        let key = i.intern_key("Shared");
        assert_eq!(key, PropKeyId::from_raw(0), "the first key is id 0 too");
        // Numerically equal, semantically distinct.
        assert_eq!(i.label_name(label), "Shared");
        assert_eq!(i.key_name(key), "Shared");
        assert_eq!(i.label_id("Shared"), Some(label));
        // The key lookup never sees the label: the key dictionary holds the
        // key id alone.
        assert_eq!(i.key_id("Shared"), Some(key));
        let other_label = i.intern_label("Other");
        assert_eq!(
            other_label.raw(),
            1,
            "labels number dense from the label table"
        );
        let other_key = i.intern_key("Other");
        assert_eq!(
            other_key,
            PropKeyId::from_raw(1),
            "keys number dense from the key table"
        );
    }

    /// The relationship-type dictionary numbers dense from 0 too, and a
    /// rel type, a label and a property key spelled the same hold
    /// independent ids across three separate dictionaries: rel-type 0,
    /// label 0 and key 0 name different tokens.
    #[test]
    fn rel_type_label_and_key_dictionaries_are_independent() {
        let i = Interner::default();
        let rel_type = i.intern_rel_type("Shared");
        assert_eq!(
            rel_type,
            RelTypeId::from_raw(0),
            "the first rel type is id 0"
        );
        let label = i.intern_label("Shared");
        assert_eq!(label.raw(), 0, "the first label is id 0 too");
        let key = i.intern_key("Shared");
        assert_eq!(key, PropKeyId::from_raw(0), "the first key is id 0 too");
        // Numerically equal, semantically distinct: each lookup sees only
        // its own dictionary.
        assert_eq!(i.rel_type_name(rel_type), "Shared");
        assert_eq!(i.label_name(label), "Shared");
        assert_eq!(i.key_name(key), "Shared");
        assert_eq!(i.rel_type_id("Shared"), Some(rel_type));
        assert_eq!(i.label_id("Shared"), Some(label));
        assert_eq!(i.key_id("Shared"), Some(key));
        // A second name is dense from each dictionary independently.
        assert_eq!(i.intern_rel_type("Other"), RelTypeId::from_raw(1));
        assert_eq!(i.intern_label("Other").raw(), 1);
        assert_eq!(i.intern_key("Other"), PropKeyId::from_raw(1));
    }

    /// The id table is append-only and concurrent `intern_key` calls race to
    /// mint ids. Every distinct string must get exactly one id, repeated
    /// interns of the same string must agree, and no id may ever resolve to
    /// the wrong string.
    #[test]
    fn intern_concurrent_ids_are_stable_and_unique() {
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc as StdArc;

        let interner = StdArc::new(Interner::default());
        let words: Vec<String> = (0..64).map(|n| format!("key-{n}")).collect();

        let handles: Vec<_> = (0..8)
            .map(|t| {
                let interner = StdArc::clone(&interner);
                let words = words.clone();
                std::thread::spawn(move || {
                    let mut seen = HashMap::new();
                    for round in 0..32 {
                        for n in 0..words.len() {
                            // Rotate start so threads interleave differently.
                            let w = &words[(n + t + round) % words.len()];
                            let id = interner.intern_key(w);
                            // Idempotent: the same string always yields the
                            // same id, even under concurrent first-sight.
                            if let Some(prev) = seen.insert(w.clone(), id) {
                                assert_eq!(prev, id, "id changed for {w}");
                            }
                            // The reverse direction must agree immediately.
                            assert_eq!(interner.key_name(id), w.as_str());
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        // Exactly one id per distinct string, and the id space is dense from 0.
        let ids: HashSet<u32> = words.iter().map(|w| interner.intern_key(w).raw()).collect();
        assert_eq!(ids.len(), words.len(), "duplicate ids for distinct strings");
        assert_eq!(*ids.iter().min().unwrap(), 0);
        assert_eq!(*ids.iter().max().unwrap(), (words.len() - 1) as u32);
    }
}
