//! ADR-0864: the graph's exact property counts — per entity kind, the live
//! row count and, per property key, how many live rows carry a non-null
//! value of each value shape. The checkpoint writer's promoted-column choice
//! reads them instead of decoding every row for the schema.
//!
//! **Where they move.** Every site that installs, changes or removes a live
//! row's property values calls in here beside its other bookkeeping: a node
//! or relationship create, a property set or remove, a delete, and a
//! checkpoint load. A commit and a WAL replay apply their ops through those
//! same sites (`apply_redo`), so the counters move at commit and never for a
//! write a transaction did not publish: a rolled-back or conflicting
//! transaction never reaches them. A write window that fails after its first
//! op is undone by `abort_write`, which recounts from the rows it left.
//!
//! **What they cost.** One small [`KeyCounts`] per key and kind, indexed by
//! the interned key id: bounded by the property vocabulary and, per key, by
//! the distinct value shapes the rows carry (the scalar shapes, plus one per
//! vector kind, family and dimension inside the engine's dimension range) —
//! never by the row count, so no `used_bytes` charge (the `rel_type_counts`
//! precedent). They are never persisted: a load counts the rows it installs,
//! one slice at a time, so a reopen needs no extra scan.

use relate_engine_api::{GlobalCounts, KeyCounts, ValueShape};
use relate_model::EntityKind;
use relate_names::PropKeyId;

use super::{live_version, Graph};
use crate::store::{
    triple_shapes, CompactProps, Interner, LiveNode, LiveRel, Payload, TRIPLE_KEYS,
};

/// A property key as a live row spells it: an interned id, or one of the
/// three fixed fields of a relationship's `Triple` payload, which carries no
/// interned ids.
#[derive(Clone, Copy, Debug)]
enum PropKey {
    Id(PropKeyId),
    Triple(usize),
}

/// The counts of one entity kind.
#[derive(Debug, Default)]
pub(super) struct KindCounts {
    rows: u64,
    /// By interned key id (the key dictionary's dense space, ADR-0900), so
    /// the table is dense up to the largest carried key: a boxed entry
    /// exists only for an id some row carries as a property key.
    by_id: Vec<Option<Box<KeyCounts>>>,
    /// By [`TRIPLE_KEYS`] position.
    triple: [KeyCounts; 3],
}

impl KindCounts {
    fn slot(&mut self, key: PropKey) -> &mut KeyCounts {
        match key {
            PropKey::Triple(at) => &mut self.triple[at],
            PropKey::Id(kid) => {
                let at = kid.index();
                if self.by_id.len() <= at {
                    self.by_id.resize_with(at + 1, || None);
                }
                self.by_id[at].get_or_insert_with(Default::default)
            }
        }
    }

    fn add(&mut self, key: PropKey, shape: ValueShape) {
        self.slot(key).add(shape);
    }

    fn remove(&mut self, key: PropKey, shape: ValueShape) {
        let removed = self.slot(key).remove(shape);
        assert!(
            removed,
            "property counts drifted: a counted value is missing at its removal"
        );
    }

    fn row_added(&mut self, props: impl Iterator<Item = (PropKey, ValueShape)>) {
        self.rows = self
            .rows
            .checked_add(1)
            .expect("count overflow: a row count past u64 is a broken store");
        for (key, shape) in props {
            self.add(key, shape);
        }
    }

    fn row_removed(&mut self, props: impl Iterator<Item = (PropKey, ValueShape)>) {
        self.rows = self
            .rows
            .checked_sub(1)
            .expect("property counts drifted: a row is removed from an empty kind");
        for (key, shape) in props {
            self.remove(key, shape);
        }
    }

    /// The non-empty key slots with their keys: the one walk of the by-id
    /// and `Triple` slots that merge, subtract and export share.
    fn slots(&self) -> impl Iterator<Item = (PropKey, &KeyCounts)> {
        let by_id = self.by_id.iter().enumerate().filter_map(|(at, counts)| {
            let kid = u32::try_from(at).expect("a key id fits u32");
            Some((PropKey::Id(PropKeyId::from_raw(kid)), counts.as_deref()?))
        });
        let triple = self
            .triple
            .iter()
            .enumerate()
            .map(|(at, counts)| (PropKey::Triple(at), counts));
        by_id.chain(triple).filter(|(_, counts)| !counts.is_empty())
    }

    /// One key's shape moved from `before` to `after` on a row that stays
    /// (`None`: absent or null on that side). The row count is unchanged.
    fn shape_moved(&mut self, key: PropKey, before: Option<ValueShape>, after: Option<ValueShape>) {
        if before == after {
            return;
        }
        if let Some(shape) = before {
            self.remove(key, shape);
        }
        if let Some(shape) = after {
            self.add(key, shape);
        }
    }

    /// Fold a slice's local counts in, by summing — the load's one lock per
    /// slice.
    fn merge(&mut self, part: &KindCounts) {
        self.rows = self
            .rows
            .checked_add(part.rows)
            .expect("count overflow: a merged row count past u64 is a broken store");
        for (key, counts) in part.slots() {
            self.slot(key).merge(counts);
        }
    }

    /// Take a slice's replaced rows out again, by their own counts.
    fn subtract(&mut self, replaced: &KindCounts) {
        self.rows = self
            .rows
            .checked_sub(replaced.rows)
            .expect("property counts drifted: more rows replaced than counted");
        for (key, counts) in replaced.slots() {
            let subtracted = self.slot(key).subtract(counts);
            assert!(
                subtracted,
                "property counts drifted: a replaced row's values were never counted"
            );
        }
    }

    /// The counts by key name, the shape the export hands the writer. The
    /// three `Triple` field names merge with an interned key of the same
    /// name (a relationship rewritten into the map form).
    fn export(&self, interner: &Interner) -> GlobalCounts {
        let mut out = GlobalCounts {
            rows: self.rows,
            keys: Default::default(),
        };
        for (key, counts) in self.slots() {
            let name = match key {
                PropKey::Id(kid) => interner.key_name(kid).to_string(),
                PropKey::Triple(at) => TRIPLE_KEYS[at].to_owned(),
            };
            out.keys.entry(name).or_default().merge(counts);
        }
        out
    }

    /// A node row's counted properties enter the tally.
    pub(super) fn note_node(&mut self, live: &LiveNode) {
        self.row_added(counted_props(&live.props));
    }

    /// A relationship row's counted properties enter the tally.
    pub(super) fn note_rel(&mut self, live: &LiveRel) {
        self.row_added(counted_payload(&live.payload));
    }
}

/// What a relationship payload looked like to the counts before an edit.
pub(super) enum RelEditBefore {
    /// The shapes of a `Triple` payload's three fields, by [`TRIPLE_KEYS`]
    /// position.
    Triple([Option<ValueShape>; 3]),
    /// The shape of the one key of a map-form payload the edit touches.
    Key(Option<ValueShape>),
}

/// Both kinds' counts, behind the graph's one `property_counts` mutex.
#[derive(Debug, Default)]
pub(super) struct PropertyCounts {
    nodes: KindCounts,
    rels: KindCounts,
}

impl PropertyCounts {
    fn kind_mut(&mut self, kind: EntityKind) -> &mut KindCounts {
        match kind {
            EntityKind::Node => &mut self.nodes,
            EntityKind::Relationship => &mut self.rels,
        }
    }
}

/// A live row's counted properties: each non-null value under its key,
/// classified by the one shared classifier.
fn counted_props<'a>(props: &'a CompactProps) -> impl Iterator<Item = (PropKey, ValueShape)> + 'a {
    props.view().iter().filter_map(|(kid, value)| {
        Some((PropKey::Id(kid), ValueShape::of_value(&value.to_owned())?))
    })
}

fn counted_payload(
    payload: &Payload<CompactProps>,
) -> impl Iterator<Item = (PropKey, ValueShape)> + '_ {
    let triple = match payload {
        Payload::Triple { amount, .. } => Some(triple_shapes(amount)),
        Payload::Other(_) => None,
    };
    let fixed = triple.into_iter().flat_map(|shapes| {
        shapes
            .into_iter()
            .enumerate()
            .filter_map(|(at, shape)| Some((PropKey::Triple(at), shape?)))
    });
    let map = match payload {
        Payload::Other(props) => Some(props),
        Payload::Triple { .. } => None,
    };
    fixed.chain(map.into_iter().flat_map(counted_props))
}

impl Graph {
    /// A node row enters the live set (create, replayed create). `shadows`:
    /// the id already owns a version chain, so a replayed re-create may sit
    /// over a still-live row, which the new row replaces in the counts. The
    /// shadowed row is tallied under its own map guard and taken out after
    /// it is released: the counts lock is never held across a map guard
    /// (`delete_node` takes them in the other order).
    pub(super) fn node_row_installed(&self, id: i64, live: &LiveNode, shadows: bool) {
        let shadowed = shadows
            .then(|| {
                let vers = self.nodes.get(&id)?;
                let prev = live_version(&vers)?;
                let mut tally = KindCounts::default();
                tally.note_node(prev.live);
                Some(tally)
            })
            .flatten();
        let mut counts = self.property_counts.lock().unwrap();
        if let Some(shadowed) = shadowed {
            counts.nodes.subtract(&shadowed);
        }
        counts.nodes.note_node(live);
    }

    /// A node row leaves the live set (delete).
    pub(super) fn node_row_removed(&self, live: &LiveNode) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.nodes.row_removed(counted_props(&live.props));
    }

    /// One node property changed from `before` to `after` (`None`: absent or
    /// null on that side). The row count is unchanged.
    pub(super) fn node_prop_changed(
        &self,
        kid: PropKeyId,
        before: Option<ValueShape>,
        after: Option<ValueShape>,
    ) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.nodes.shape_moved(PropKey::Id(kid), before, after);
    }

    /// A relationship row enters the live set; see
    /// [`Self::node_row_installed`] for `shadows`.
    pub(super) fn rel_row_installed(&self, id: i64, live: &LiveRel, shadows: bool) {
        let shadowed = shadows
            .then(|| {
                let vers = self.rels.get(&id)?;
                let prev = live_version(&vers)?;
                let mut tally = KindCounts::default();
                tally.note_rel(prev.live);
                Some(tally)
            })
            .flatten();
        let mut counts = self.property_counts.lock().unwrap();
        if let Some(shadowed) = shadowed {
            counts.rels.subtract(&shadowed);
        }
        counts.rels.note_rel(live);
    }

    /// A relationship row leaves the live set.
    pub(super) fn rel_row_removed(&self, payload: &Payload<CompactProps>) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.rels.row_removed(counted_payload(payload));
    }

    /// What a relationship edit needs of the payload before it: the shapes
    /// of the three fixed fields of a `Triple` payload, or the shape of the
    /// one key an edit of a map-form payload touches. No allocation either
    /// way — a `SET` on a relationship is a hot path.
    pub(super) fn rel_edit_before(
        &self,
        payload: &Payload<CompactProps>,
        key: &str,
    ) -> RelEditBefore {
        match payload {
            Payload::Triple { amount, .. } => RelEditBefore::Triple(triple_shapes(amount)),
            Payload::Other(props) => RelEditBefore::Key(
                self.interner
                    .key_id(key)
                    .and_then(|kid| props.view().get(kid))
                    .and_then(|v| ValueShape::of_value(&v.to_owned())),
            ),
        }
    }

    /// A relationship's payload was edited (`key` set or removed): move the
    /// counts from `before` to what `after` carries. A map-form payload (or
    /// a `Triple` that stayed one) changes only the shapes that differ; a
    /// `Triple` the edit promoted to the map form swaps all its properties
    /// (`Payload::set` and `remove` promote it, and the form never goes
    /// back).
    pub(super) fn rel_payload_edited(
        &self,
        before: RelEditBefore,
        after: &Payload<CompactProps>,
        key: &str,
    ) {
        let mut counts = self.property_counts.lock().unwrap();
        let rels = &mut counts.rels;
        match (before, after) {
            (RelEditBefore::Key(before), Payload::Other(props)) => {
                let after = self
                    .interner
                    .key_id(key)
                    .and_then(|kid| props.view().get(kid))
                    .and_then(|v| ValueShape::of_value(&v.to_owned()));
                if before != after {
                    // A key with a value on either side has an id.
                    let kid = self
                        .interner
                        .key_id(key)
                        .expect("an edited key with a counted value is interned");
                    rels.shape_moved(PropKey::Id(kid), before, after);
                }
            }
            (RelEditBefore::Triple(before), Payload::Triple { amount, .. }) => {
                let after = triple_shapes(amount);
                for (at, (before, after)) in before.into_iter().zip(after).enumerate() {
                    rels.shape_moved(PropKey::Triple(at), before, after);
                }
            }
            (RelEditBefore::Triple(before), Payload::Other(props)) => {
                for (at, shape) in before.into_iter().enumerate() {
                    if let Some(shape) = shape {
                        rels.remove(PropKey::Triple(at), shape);
                    }
                }
                for (key, shape) in counted_props(props) {
                    rels.add(key, shape);
                }
            }
            (RelEditBefore::Key(_), Payload::Triple { .. }) => {
                unreachable!("a map-form payload never turns back into a Triple")
            }
        }
    }

    /// The exact property counts of one kind, by key name (ADR-0864). The
    /// checkpoint cut calls it while it holds the publication boundary the
    /// commits also take, so the copy matches the rows the cut dumps.
    pub fn property_counts(&self, kind: EntityKind) -> GlobalCounts {
        let mut counts = self.property_counts.lock().unwrap();
        counts.kind_mut(kind).export(&self.interner)
    }

    /// Recount both kinds from the live rows: the repair an aborted write
    /// window runs after it takes its versions back (`abort_write`), beside
    /// the adjacency and index rebuilds.
    pub(super) fn rebuild_property_counts(&self) {
        let mut fresh = PropertyCounts::default();
        self.nodes.for_each(|_id, vers| {
            if let Some(v) = live_version(vers) {
                fresh.nodes.note_node(v.live);
            }
        });
        self.rels.for_each(|_id, vers| {
            if let Some(v) = live_version(vers) {
                fresh.rels.note_rel(v.live);
            }
        });
        *self.property_counts.lock().unwrap() = fresh;
    }

    /// A checkpoint load slice's effect on the counts: the rows it installed
    /// (`part`), less the earlier rows of the same ids it replaced
    /// (`replaced`) — overlapping legacy parts can hold an id twice
    /// (ADR-0183), and the later row wins. One lock per slice.
    pub(super) fn counts_loaded(&self, kind: EntityKind, part: &KindCounts, replaced: &KindCounts) {
        let mut counts = self.property_counts.lock().unwrap();
        let counts = counts.kind_mut(kind);
        counts.merge(part);
        counts.subtract(replaced);
    }
}
