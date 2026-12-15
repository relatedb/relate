//! The compact live property map (ADR-0033) and the tagged-JSON byte
//! counters it shares with the relationship payload, in their own module:
//! the store's property-record half, split out of `store.rs` so the parent
//! keeps the live records (the repo's one-theme-per-file shape).

use std::collections::BTreeMap;
use std::io::Write;

use relate_core::{Error, PropertyMap, Result, Value};
use relate_names::PropKeyId;

use super::{Interner, NameCache};
use crate::props::is_stored_property;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct CompactProps {
    keys: Vec<PropKeyId>,
    vals: Vec<Value>,
}

/// Copy one vector at its policy capacity (ADR-0908): an exactly sized
/// source (capacity == length, the restore shape) stays exact; any other
/// source is refitted to the reserved ladder, the capacity the byte account
/// prices. A derived `Vec` clone would allocate capacity == length for
/// both, drifting a grown record off the ladder on copy-on-write.
fn clone_at_policy<T: Clone>(src: &Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(src);
    if src.capacity() != src.len() {
        crate::memory::fit_reserved(&mut out);
    }
    out
}

impl Clone for CompactProps {
    /// The clone preserves capacity == policy (ADR-0908): the version chain
    /// clones the live record on copy-on-write, and an overwrite of an
    /// existing key never refits, so the source's capacity is the record's
    /// state: exact stays exact, everything else lands on the ladder.
    fn clone(&self) -> Self {
        Self {
            keys: clone_at_policy(&self.keys),
            vals: clone_at_policy(&self.vals),
        }
    }
}

impl CompactProps {
    pub(crate) fn from_map(interner: &Interner, map: BTreeMap<String, Value>) -> Self {
        Self::from_entries(
            map.into_iter()
                .map(|(key, value)| (interner.intern_key(&key), value)),
        )
    }

    /// [`Self::from_map`] for a node build (ADR-0929): both vectors are
    /// allocated once at the stored count, exactly, as restore does
    /// ([`Self::from_map_ref_exact`]). The first `set` or `remove` refits
    /// to the ladder ([`Self::fit`]), so live growth keeps its policy.
    /// Relationship payloads keep [`Self::from_map`].
    pub(crate) fn from_map_exact(interner: &Interner, map: BTreeMap<String, Value>) -> Self {
        let stored = map.values().filter(|v| is_stored_property(v)).count();
        Self::from_entries_exact(
            stored,
            map.into_iter()
                .map(|(key, value)| (interner.intern_key(&key), value)),
        )
    }

    /// [`Self::from_map`] over a shared map read in place — the restore
    /// row's shape: keys are interned through the slice's [`NameCache`] and
    /// values cloned (each a shared payload or a scalar), so the map is never
    /// deep-cloned and each distinct key is looked up once per slice.
    pub(crate) fn from_map_ref(
        interner: &Interner,
        names: &mut NameCache,
        map: &PropertyMap,
    ) -> Self {
        Self::from_entries(
            map.iter()
                .map(|(key, value)| (names.id(interner, key), value.clone())),
        )
    }

    /// [`Self::from_map_ref`] sized to the stored count exactly — the
    /// checkpoint node restore's shape. A restore knows each node's final
    /// property count, so the reserved ladder's slack (up to the next power
    /// of two) is dead capacity until a later write: both vectors are
    /// allocated once at the counted size, with no ladder transient. The
    /// first `set` or `remove` re-fits to the ladder ([`Self::fit`]), so
    /// live growth keeps its policy. Scope is node property vectors: the
    /// relationship restore keeps [`Self::from_map_ref`]. The byte account
    /// charges what the record holds ([`Self::heap_bytes`], ADR-0908).
    pub(crate) fn from_map_ref_exact(
        interner: &Interner,
        names: &mut NameCache,
        map: &PropertyMap,
    ) -> Self {
        let stored = map.iter().filter(|(_, v)| is_stored_property(v)).count();
        Self::from_entries_exact(
            stored,
            map.iter()
                .map(|(key, value)| (names.id(interner, key), value.clone())),
        )
    }

    /// The one fill the exact-sized spellings feed: `stored` is the count
    /// of entries [`is_stored_property`] keeps, so both vectors are
    /// allocated once at that size with no ladder transient.
    fn from_entries_exact(
        stored: usize,
        entries: impl Iterator<Item = (PropKeyId, Value)>,
    ) -> Self {
        let mut keys = Vec::with_capacity(stored);
        let mut vals = Vec::with_capacity(stored);
        for (key, value) in entries.filter(|(_, v)| is_stored_property(v)) {
            keys.push(key);
            vals.push(value);
        }
        debug_assert_eq!((keys.len(), keys.capacity()), (stored, stored));
        Self { keys, vals }
    }

    /// The one fill the ladder-sized spellings feed: interned key ids beside
    /// their stored values (see [`is_stored_property`]), fitted.
    fn from_entries(entries: impl Iterator<Item = (PropKeyId, Value)>) -> Self {
        let (keys, vals) = entries
            .filter(|(_, value)| is_stored_property(value))
            .unzip();
        let mut props = Self { keys, vals };
        props.fit();
        props
    }

    /// Heap of the two vectors, from their real capacities (ADR-0908): the
    /// one figure the node account, the census and the live-size oracle
    /// read. A grown record sits on the reserved ladder, so it equals the
    /// reserved-length model; an exactly restored record is smaller.
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::memory::vec_heap_exact;
        use std::mem::size_of;
        vec_heap_exact(self.keys.capacity(), size_of::<PropKeyId>() as u64)
            + vec_heap_exact(self.vals.capacity(), size_of::<Value>() as u64)
    }

    pub(crate) fn to_map(&self, interner: &Interner) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        for (k, v) in self.keys.iter().zip(self.vals.iter()) {
            m.insert(String::from(interner.key_name(*k)), v.clone());
        }
        m
    }

    /// [`Self::to_map`] in the representation the result seam shares: the
    /// same name-sorted entries `PropertyMap`'s `From<BTreeMap>` produces
    /// ([`PropertyMap::from_entries`] sorts by key and keeps the last of a
    /// repeated key, as `BTreeMap` insertion does), built without staging a
    /// `BTreeMap` first.
    pub(crate) fn to_property_map(&self, interner: &Interner) -> PropertyMap {
        PropertyMap::from_entries(
            self.keys
                .iter()
                .zip(self.vals.iter())
                .map(|(k, v)| (String::from(interner.key_name(*k)), v.clone()))
                .collect(),
        )
    }

    /// The slot holding `key`, the one scan `get`/`set`/`remove` share.
    fn slot_of(&self, key: PropKeyId) -> Option<usize> {
        self.keys.iter().position(|&k| k == key)
    }

    pub(crate) fn get(&self, key: PropKeyId) -> Option<&Value> {
        self.slot_of(key).map(|i| &self.vals[i])
    }

    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    #[cfg(test)]
    pub(crate) fn key_capacity(&self) -> usize {
        self.keys.capacity()
    }

    #[cfg(test)]
    pub(crate) fn val_capacity(&self) -> usize {
        self.vals.capacity()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (PropKeyId, &Value)> {
        self.keys.iter().copied().zip(self.vals.iter())
    }

    fn fit(&mut self) {
        crate::memory::fit_reserved(&mut self.keys);
        crate::memory::fit_reserved(&mut self.vals);
    }

    pub(crate) fn keys_as_strings(&self, interner: &Interner) -> Vec<String> {
        self.keys
            .iter()
            .map(|k| String::from(interner.key_name(*k)))
            .collect()
    }

    pub(crate) fn set(&mut self, key: PropKeyId, value: Value) {
        if let Some(i) = self.slot_of(key) {
            self.vals[i] = value;
        } else {
            self.keys.push(key);
            self.vals.push(value);
            self.fit();
        }
    }

    pub(crate) fn remove(&mut self, key: PropKeyId) {
        if let Some(i) = self.slot_of(key) {
            self.keys.remove(i);
            self.vals.remove(i);
            self.fit();
        }
    }

    /// Tagged JSON byte length of this map, borrowing each value.
    pub(crate) fn tagged_json_len(&self, interner: &Interner) -> Result<u64> {
        json_len(&BorrowedProps {
            interner,
            props: self,
        })
    }
}

/// The one overflow message the byte-count arithmetic reports.
const BYTE_OVERFLOW_MSG: &str = "checkpoint byte count overflow";

struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other(BYTE_OVERFLOW_MSG))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn json_len(value: &impl serde::Serialize) -> Result<u64> {
    let mut sink = ByteCount(0);
    serde_json::to_writer(&mut sink, value).map_err(|e| Error::storage(e.to_string()))?;
    Ok(sink.0)
}

pub(super) fn add_bytes(sum: u64, extra: u64) -> Result<u64> {
    sum.checked_add(extra)
        .ok_or_else(|| Error::storage(BYTE_OVERFLOW_MSG))
}

/// Property map serialized in stored order. JSON object length does not
/// depend on key order; values serialize through [`Value`]'s tagged form.
struct BorrowedProps<'a> {
    interner: &'a Interner,
    props: &'a CompactProps,
}

impl serde::Serialize for BorrowedProps<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.props.keys.len()))?;
        for (key, value) in self.props.iter() {
            map.serialize_entry(self.interner.key_name(key), value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{reserved_len, vec_heap_exact};

    use crate::test_support::{ladder_probe_props, LADDER_PROBE_COUNTS as COUNTS};

    fn row(n: usize) -> std::sync::Arc<PropertyMap> {
        PropertyMap::share(ladder_probe_props(n))
    }

    fn restored(interner: &Interner, n: usize) -> CompactProps {
        CompactProps::from_map_ref_exact(interner, &mut NameCache::default(), &row(n))
    }

    fn assert_ladder(p: &CompactProps) {
        assert_eq!(p.key_capacity(), reserved_len(p.len()));
        assert_eq!(p.val_capacity(), reserved_len(p.len()));
    }

    /// The direct shared-map build matches the `BTreeMap` staging path
    /// exactly. The record stores insertion order, so both paths must
    /// produce the same name-sorted entries and fitted capacity.
    #[test]
    fn to_property_map_matches_the_btreemap_staging_path() {
        let interner = Interner::default();
        let mut p = CompactProps::default();
        // Insert out of name order: the map must come back name-sorted.
        p.set(interner.intern_key("zeta"), Value::Int(1));
        p.set(interner.intern_key("alpha"), Value::Int(2));
        p.set(interner.intern_key("mid"), Value::Int(3));
        let direct = p.to_property_map(&interner);
        let staged = PropertyMap::from(p.to_map(&interner));
        assert_eq!(direct, staged);
        assert_eq!(direct.slot_capacity(), staged.slot_capacity());
        let keys: Vec<&str> = direct.keys().map(String::as_str).collect();
        assert_eq!(keys, ["alpha", "mid", "zeta"]);
    }

    #[test]
    fn a_restored_vector_is_sized_to_its_count_and_heap_bytes_reads_capacity() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = restored(&interner, n);
            assert_eq!((p.len(), p.key_capacity(), p.val_capacity()), (n, n, n));
            assert_eq!(
                p.heap_bytes(),
                vec_heap_exact(n, std::mem::size_of::<PropKeyId>() as u64)
                    + vec_heap_exact(n, std::mem::size_of::<Value>() as u64),
                "n = {n}"
            );
        }
    }

    #[test]
    fn a_clone_of_a_grown_record_stays_on_the_ladder_and_matches_the_account() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = CompactProps::from_map_ref(&interner, &mut NameCache::default(), &row(n));
            let c = p.clone();
            assert_eq!(c, p);
            assert_ladder(&c);
            assert_eq!(c.heap_bytes(), p.heap_bytes(), "n = {n}");
            assert_eq!(c.heap_bytes(), crate::memory::prop_vec_heap(n), "n = {n}");
        }
    }

    #[test]
    fn a_clone_of_an_exactly_restored_record_stays_exact() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = restored(&interner, n);
            let c = p.clone();
            assert_eq!(c, p);
            assert_eq!((c.key_capacity(), c.val_capacity()), (n, n), "n = {n}");
            assert_eq!(c.heap_bytes(), p.heap_bytes(), "n = {n}");
        }
    }

    #[test]
    fn a_clone_after_overwriting_an_existing_key_keeps_the_policy_capacity() {
        let interner = Interner::default();
        for n in COUNTS.into_iter().filter(|n| *n > 0) {
            let mut p = CompactProps::from_map_ref(&interner, &mut NameCache::default(), &row(n));
            let key = p
                .iter()
                .next()
                .map(|(k, _)| k)
                .expect("a row-built record holds at least one property");
            p.set(key, Value::Int(-7));
            let c = p.clone();
            assert_eq!(c.get(key), Some(&Value::Int(-7)));
            assert_ladder(&c);
            assert_eq!(c.heap_bytes(), crate::memory::prop_vec_heap(n), "n = {n}");
            // Cloning twice (a version chain of copies) does not drift.
            assert_eq!(
                c.clone().heap_bytes(),
                crate::memory::prop_vec_heap(n),
                "n = {n}"
            );

            let mut r = restored(&interner, n);
            r.set(key, Value::Int(-7));
            let rc = r.clone();
            assert_eq!((rc.key_capacity(), rc.val_capacity()), (n, n), "n = {n}");
        }
    }

    #[test]
    fn a_clone_that_grows_lands_on_the_ladder() {
        let interner = Interner::default();
        let mut c = restored(&interner, 9).clone();
        c.set(interner.intern_key("extra"), Value::Int(1));
        assert_ladder(&c);
    }

    #[test]
    fn the_reserved_spelling_keeps_the_ladder() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = CompactProps::from_map_ref(&interner, &mut NameCache::default(), &row(n));
            assert_ladder(&p);
        }
    }

    #[test]
    fn the_first_add_to_a_restored_node_lands_on_the_ladder_and_keeps_everything() {
        let interner = Interner::default();
        for n in COUNTS {
            let mut p = restored(&interner, n);
            let before = p.to_map(&interner);
            p.set(interner.intern_key("extra"), Value::Int(-1));
            assert_eq!(p.len(), n + 1);
            assert_ladder(&p);
            let mut want = before;
            want.insert("extra".into(), Value::Int(-1));
            assert_eq!(p.to_map(&interner), want, "n = {n}");
        }
    }

    #[test]
    fn a_run_of_adds_on_a_restored_node_follows_the_ladder_not_one_realloc_each() {
        let interner = Interner::default();
        let start = 9;
        let adds = 200;
        let mut p = restored(&interner, start);
        let mut capacity_changes = 0;
        let mut last = p.val_capacity();
        for i in 0..adds {
            p.set(interner.intern_key(&format!("add{i}")), Value::Int(i));
            if p.val_capacity() != last {
                capacity_changes += 1;
                last = p.val_capacity();
            }
            assert_ladder(&p);
        }
        // The exact start rung (9) moves to 16 on the first add, then one
        // change per power of two up to the final length.
        let rungs = (start + 1..=start + adds as usize)
            .map(reserved_len)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert_eq!(capacity_changes, rungs);
        assert!(capacity_changes < adds as usize / 10);
        assert_eq!(p.len(), start + adds as usize);
    }

    #[test]
    fn a_live_written_vector_stays_on_the_ladder_through_sets_and_removes() {
        let interner = Interner::default();
        let mut p = CompactProps::default();
        for i in 0..40u32 {
            p.set(interner.intern_key(&format!("k{i}")), Value::Int(i as i64));
            assert_ladder(&p);
        }
        for i in (0..40u32).step_by(3) {
            p.remove(interner.intern_key(&format!("k{i}")));
            assert_ladder(&p);
        }
    }

    fn built(interner: &Interner, n: usize) -> CompactProps {
        CompactProps::from_map_exact(interner, ladder_probe_props(n).into_iter().collect())
    }

    #[test]
    fn a_map_built_record_is_exact_where_the_ladder_would_round_up() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = built(&interner, n);
            assert_eq!((p.len(), p.key_capacity(), p.val_capacity()), (n, n, n));
            assert_eq!(p.heap_bytes(), restored(&interner, n).heap_bytes());
            assert!(p.heap_bytes() <= crate::memory::prop_vec_heap(n), "n = {n}");
        }
        // The distinguishing input: 10 properties are 16 slots on the
        // ladder and 10 exactly (6 dead slots per vector).
        let ten = built(&interner, 10);
        assert_eq!(reserved_len(10), 16);
        assert_eq!(ten.val_capacity(), 10);
        assert_eq!(
            crate::memory::prop_vec_heap(10) - ten.heap_bytes(),
            6 * (std::mem::size_of::<PropKeyId>() + std::mem::size_of::<Value>()) as u64
        );
    }

    #[test]
    fn a_map_built_record_drops_unstored_values_without_dead_capacity() {
        let interner = Interner::default();
        let mut map: BTreeMap<String, Value> = ladder_probe_props(5).into_iter().collect();
        map.insert("nothing".into(), Value::Null);
        let p = CompactProps::from_map_exact(&interner, map);
        assert_eq!((p.len(), p.key_capacity(), p.val_capacity()), (5, 5, 5));
    }

    #[test]
    fn a_map_built_record_grows_on_the_ladder_and_clones_exact() {
        let interner = Interner::default();
        let mut p = built(&interner, 10);
        let c = p.clone();
        assert_eq!((c.key_capacity(), c.val_capacity()), (10, 10));
        p.set(interner.intern_key("extra"), Value::Int(1));
        assert_ladder(&p);
        assert_eq!(p.val_capacity(), 16);
    }
}
