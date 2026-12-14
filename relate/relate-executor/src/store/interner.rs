//! The token dictionaries behind label, relationship-type and property-key
//! ids (ADR-0033, ADR-0900), and their plan-time [`TokenResolver`] seam
//! (ADR-0541). Labels and relationship types have their own dictionaries;
//! property keys still use the one append-only interner below until their
//! own dictionary lands.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use relate_names::{LabelId, RelTypeId};

use super::token_dict::TokenDict;

#[derive(Debug, Default)]
pub(crate) struct Interner {
    /// The label dictionary: dense `LabelId`s, lock-free id→name reads.
    labels: TokenDict<LabelId>,
    /// The relationship-type dictionary: dense `RelTypeId`s, lock-free
    /// id→name reads. A separate id space from labels and from the shared
    /// property-key interner below (ADR-0900).
    rel_types: TokenDict<RelTypeId>,
    to_id: DashMap<Arc<str>, u32>,
    /// Dense, append-only id→string table. Entries are never removed or
    /// reassigned, so a read for a committed id is a plain shard lookup; only
    /// `intern` mutates (on first sight of a string).
    to_str: DashMap<u32, Arc<str>>,
    /// Monotonic id source. Separate from `to_str.len()` so two concurrent
    /// first-time interns of distinct strings cannot observe the same len.
    next_id: AtomicU32,
    /// The interner's whole retained bytes: distinct interned strings
    /// (`Arc` clones are not added again) plus the label-vec cache's own
    /// copies. One counter, so the store's enforced logical-size account
    /// sees the cache too.
    bytes: AtomicU64,
    /// One label vector per distinct label-id list. Walk stubs clone the
    /// `Arc` instead of rebuilding the strings.
    label_vecs: DashMap<Vec<LabelId>, Arc<Vec<String>>>,
}

#[cfg(test)]
thread_local! {
    /// `Interner::get_id` calls on this thread — test-only, read through
    /// [`take_get_id_calls`].
    static GET_ID_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Returns and resets this thread's `Interner::get_id` call count.
#[cfg(test)]
pub(crate) fn take_get_id_calls() -> u64 {
    GET_ID_CALLS.with(|c| c.replace(0))
}

impl relate_names::TokenResolver for Interner {
    fn resolve(&self, name: &str) -> relate_names::Token {
        match self.get_id(name) {
            Some(id) => relate_names::Token::Id(relate_names::TokenId(id)),
            None => relate_names::Token::Absent,
        }
    }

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
}

impl Interner {
    pub(crate) fn intern(&self, s: &str) -> u32 {
        if let Some(id) = self.to_id.get(s) {
            return *id;
        }
        // `entry` holds the shard write lock, so a concurrent `intern` of the
        // same string takes the occupied arm and both callers get one id.
        match self.to_id.entry(Arc::from(s)) {
            dashmap::mapref::entry::Entry::Occupied(e) => *e.get(),
            dashmap::mapref::entry::Entry::Vacant(e) => {
                let arc = e.key().clone();
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                // Publish id→str before the id is reachable via `to_id`, so a
                // `get(id)` that observes the id always finds the string.
                self.to_str.insert(id, arc);
                e.insert(id);
                self.bytes.fetch_add(
                    crate::memory::interned_string_bytes(s.len()),
                    Ordering::Relaxed,
                );
                id
            }
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed) + self.labels.bytes() + self.rel_types.bytes()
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

    /// Distinct interned strings — the census harness's key count.
    #[cfg(feature = "research")]
    pub(crate) fn key_count(&self) -> usize {
        self.to_id.len() + self.labels.len() + self.rel_types.len()
    }

    pub(crate) fn get_id(&self, s: &str) -> Option<u32> {
        #[cfg(test)]
        GET_ID_CALLS.with(|c| c.set(c.get() + 1));
        self.to_id.get(s).map(|v| *v)
    }

    /// Reverse lookup of an interned id. Every reachable id was published
    /// by [`Interner::intern`] before use, so a miss is a bug, not data:
    /// panic instead of silently returning the empty string.
    pub(crate) fn get(&self, id: u32) -> Arc<str> {
        self.to_str
            .get(&id)
            .map(|v| Arc::clone(&*v))
            .expect("interned id is published before use")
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
    fn intern_roundtrip() {
        let i = Interner::default();
        let a = i.intern("TRANSFER");
        let b = i.intern("TRANSFER");
        assert_eq!(a, b);
        assert_eq!(&*i.get(a), "TRANSFER");
        assert_eq!(i.get_id("OTHER"), None);
    }

    #[test]
    fn resolver_matches_interner_ids() {
        use relate_names::{Token, TokenId, TokenResolver};
        let i = Interner::default();
        // Property keys use the shared interner's id space (the last kind
        // still on it); labels and relationship types have their own
        // dictionaries (ADR-0900).
        for name in ["since", "age"] {
            let id = i.intern(name);
            assert_eq!(i.resolve(name), Token::Id(TokenId(id)));
        }
        let knows = i.intern_rel_type("KNOWS");
        assert_eq!(i.resolve_rel_type("KNOWS"), Token::Id(knows));
        for name in ["Absent", "MISSING", "nokey"] {
            assert_eq!(i.resolve(name), Token::Absent);
            assert_eq!(i.resolve_rel_type(name), Token::Absent);
        }
    }

    /// The label dictionary numbers dense from 0, and a label and a property
    /// key spelled the same hold independent ids: the two dictionaries are
    /// separate, so label 0 and key 0 may name different tokens.
    #[test]
    fn label_and_key_dictionaries_are_independent() {
        let i = Interner::default();
        let label = i.intern_label("Shared");
        assert_eq!(label.raw(), 0, "the first label interned is id 0");
        let key = i.intern("Shared");
        assert_eq!(key, 0, "the first key interned is id 0 too");
        // Numerically equal, semantically distinct.
        assert_eq!(i.label_name(label), "Shared");
        assert_eq!(&*i.get(key), "Shared");
        assert_eq!(i.label_id("Shared"), Some(label));
        // The shared lookup never sees the label: the key dictionary holds
        // the key id alone.
        assert_eq!(i.get_id("Shared"), Some(key));
        let other_label = i.intern_label("Other");
        assert_eq!(
            other_label.raw(),
            1,
            "labels number dense from the label table"
        );
        let other_key = i.intern("Other");
        assert_eq!(other_key, 1, "keys number dense from the key table");
    }

    /// The relationship-type dictionary numbers dense from 0 too, and a
    /// rel type, a label and a property key spelled the same hold
    /// independent ids across three separate dictionaries: rel-type 0,
    /// label 0 and key 0 name different tokens.
    #[test]
    fn rel_type_label_and_key_dictionaries_are_independent() {
        use relate_names::RelTypeId;
        let i = Interner::default();
        let rel_type = i.intern_rel_type("Shared");
        assert_eq!(
            rel_type,
            RelTypeId::from_raw(0),
            "the first rel type is id 0"
        );
        let label = i.intern_label("Shared");
        assert_eq!(label.raw(), 0, "the first label is id 0 too");
        let key = i.intern("Shared");
        assert_eq!(key, 0, "the first key is id 0 too");
        // Numerically equal, semantically distinct: each lookup sees only
        // its own dictionary.
        assert_eq!(i.rel_type_name(rel_type), "Shared");
        assert_eq!(i.label_name(label), "Shared");
        assert_eq!(&*i.get(key), "Shared");
        assert_eq!(i.rel_type_id("Shared"), Some(rel_type));
        assert_eq!(i.label_id("Shared"), Some(label));
        assert_eq!(i.get_id("Shared"), Some(key));
        // A second name is dense from each dictionary independently.
        assert_eq!(i.intern_rel_type("Other"), RelTypeId::from_raw(1));
        assert_eq!(i.intern_label("Other").raw(), 1);
        assert_eq!(i.intern("Other"), 1);
    }

    #[test]
    #[should_panic(expected = "interned id is published before use")]
    fn get_unknown_id_panics() {
        let i = Interner::default();
        let _ = i.get(0);
    }

    /// The id table is append-only and concurrent `intern` calls race to mint
    /// ids. Every distinct string must get exactly one id, repeated interns of
    /// the same string must agree, and no id may ever resolve to the wrong
    /// string (which the old `len()`-based counter could cause).
    #[test]
    fn intern_concurrent_ids_are_stable_and_unique() {
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc as StdArc;

        let interner = StdArc::new(Interner::default());
        let words: Vec<String> = (0..64).map(|n| format!("label-{n}")).collect();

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
                            let id = interner.intern(w);
                            // Idempotent: the same string always yields the
                            // same id, even under concurrent first-sight.
                            if let Some(prev) = seen.insert(w.clone(), id) {
                                assert_eq!(prev, id, "id changed for {w}");
                            }
                            // The reverse direction must agree immediately.
                            assert_eq!(&*interner.get(id), w.as_str());
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        // Exactly one id per distinct string, and the id space is dense from 0.
        let ids: HashSet<u32> = words.iter().map(|w| interner.intern(w)).collect();
        assert_eq!(ids.len(), words.len(), "duplicate ids for distinct strings");
        assert_eq!(*ids.iter().min().unwrap(), 0);
        assert_eq!(*ids.iter().max().unwrap(), (words.len() - 1) as u32);
    }
}
