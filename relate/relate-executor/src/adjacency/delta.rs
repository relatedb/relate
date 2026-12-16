//! The live delta tier of the adjacency store (ADR-0031 / ADR-0033): the
//! per-node typed hop chunks in `ts`-DESC order, and the fold that moves
//! them into the node's sealed region of the graph-level arena
//! ([`super::SealedArena`], ADR-0551 / ADR-0599).

use std::mem::size_of;

use relate_core::RelId;
use relate_names::RelTypeId;

use crate::UsedSet;

use super::{
    hop_count, merge_chunk, reclaim, SealedRegion, Supersede, Tombstone, COMPACTION_DELTA_FLOOR,
    PHYSICAL_READ_TS, RESTORE_SEAL_HOPS, STABILITY_SEAL_FLOOR,
};

/// One hop in a typed chunk, as the chunk stores it: the rel id and its
/// raw integer `ts` — 16 bytes (the `Option<i64>` ts had no niche and
/// alone cost the other 8). Whether a hop carries a ts at all is the
/// chunk's presence boundary ([`DeltaChunk::absent`]), never the value:
/// `ts` is user-settable, so no value is provably reserved, and the raw
/// `ts` of an absent hop is dead payload, filled with `0` so the stored
/// bytes stay deterministic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdjHop {
    pub ts: i64,
    pub id: RelId,
}

/// A hop with its ts presence resolved — the shape every presence-aware
/// boundary sees: the write input, the read output, the batch sorts and
/// merges. [`DeltaChunk`] converts to and from [`AdjHop`] at its edge,
/// the one place presence is packed or unpacked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hop {
    pub ts: Option<i64>,
    pub id: RelId,
}

/// Decode one raw hop's presence: `present` picks the side of the
/// boundary the hop sits on. The one decode of the presence encoding —
/// [`resolve`]'s element spelling, shared by the read paths
/// ([`merge_chunk`], `TypedAdj`'s iteration), the tests and the insert's
/// comparator.
fn resolve_one(h: &AdjHop, present: bool) -> Hop {
    Hop {
        ts: present.then_some(h.ts),
        id: h.id,
    }
}

/// Resolve hop `i` of a raw hop slice whose first `absent` entries carry
/// no ts.
pub(crate) fn resolve(hops: &[AdjHop], absent: u32, i: usize) -> Hop {
    resolve_one(&hops[i], i >= absent as usize)
}

/// [`resolve`]'s inverse — the one encode of the presence boundary's dead
/// payload, so no second site can pack it differently.
impl From<Hop> for AdjHop {
    fn from(h: Hop) -> Self {
        AdjHop {
            ts: h.ts.unwrap_or(0),
            id: h.id,
        }
    }
}

/// One typed chunk of the delta tier: the header — `type_id` plus the
/// presence boundary in the 4 bytes of padding the old `(u32, Vec)`
/// tuple always carried — and the raw hop vector.
///
/// `absent` counts the leading hops with no ts: `cmp_ts_desc` orders
/// missing-ts hops first, so absence is always a prefix and the boundary
/// is the chunk's whole presence state — `0` is all-present,
/// `hops.len()` is all-absent, and between them the mixed chunk (a
/// per-hop bitmap would spill a `Vec<u64>` — one word even for a
/// ≤64-hop chunk — to say strictly less).
///
/// `noted_len` + `held` are the two-pass stability baseline the adaptive
/// seal floor reads: the hop count the previous fold pass noted, and
/// whether a second pass found the same length — a chunk at the same
/// length two passes running has stopped growing, so the
/// [`STABILITY_SEAL_FLOOR`] arm seals it below the knee. The stride is
/// 40 B — the u32 count and the bool fit the padding before the hop
/// vector's own word — the entry size the floor arithmetic charts.
#[derive(Clone, Debug)]
pub(crate) struct DeltaChunk {
    pub type_id: RelTypeId,
    /// The presence boundary — the count of leading absent hops. Private
    /// like the stability baseline: it is written only by the chunk's own
    /// arms ([`Self::set_hops`], `insert_hop`, [`Self::remove_hop`],
    /// [`Self::take_hops`]) and read through [`Self::absent_len`], so no
    /// outside writer can move `hops` and the boundary independently.
    absent: u32,
    /// Hop count at the previous fold pass — 0 until first noted, which
    /// no non-empty chunk equals, so an unnoted chunk is never
    /// stability-sealed. Private: the baseline is written only by
    /// [`DeltaChunk::set_baseline`].
    noted_len: u32,
    /// Whether the chunk held its noted length across a second pass —
    /// what tells a chunk that paused for one interval from one that
    /// stopped growing: only the latter seals.
    held: bool,
    pub hops: Vec<AdjHop>,
}

impl DeltaChunk {
    /// An empty chunk for `type_id`: every other field at its default. The
    /// one constructor beside [`DeltaChunk::set_hops`], because a chunk's
    /// type id is never a default — the first type interned is a real type,
    /// so a `Default` chunk would carry a fabricated id (ADR-0900).
    pub(crate) fn empty(type_id: RelTypeId) -> Self {
        Self {
            type_id,
            absent: 0,
            noted_len: 0,
            held: false,
            hops: Vec::new(),
        }
    }

    /// The presence boundary as the read paths and the tests see it.
    pub(crate) fn absent_len(&self) -> u32 {
        self.absent
    }

    /// Remove `rid`'s hop, keeping the chunk's order and presence
    /// boundary — the removal's one spelling, so `hops` and the boundary
    /// never move independently. Returns whether a hop was removed.
    pub(crate) fn remove_hop(&mut self, rid: RelId) -> bool {
        let Some(i) = self.hops.iter().position(|h| h.id == rid) else {
            return false;
        };
        self.hops.remove(i);
        // A removed absent hop shrinks the presence prefix by one.
        if i < self.absent as usize {
            self.absent -= 1;
        }
        true
    }

    /// Sorted insert of one hop, maintaining `cmp_ts_desc` order and the
    /// chunk's presence boundary — the fourth boundary writer, beside its
    /// three siblings. The chunk's two sorted ranges — the absent head by
    /// id DESC, the present tail by (ts, id) DESC — are `cmp_ts_desc`
    /// partitioned by presence, so the probe searches the one range the
    /// hop belongs to: an absent hop can only land inside the head (it
    /// orders before every present hop) and grows the boundary by one; a
    /// present hop lands in the tail and leaves it alone.
    fn insert_hop(&mut self, hop: Hop) {
        let absent = self.absent as usize;
        // The range the hop belongs to, and that range's element decode: an
        // absent hop searches the head by id, a present hop the tail by
        // (ts, id). One search, one offset.
        let (range, decode): (std::ops::Range<usize>, fn(&AdjHop) -> Hop) = match hop.ts {
            None => (0..absent, |h| resolve_one(h, false)),
            Some(_) => (absent..self.hops.len(), |h| resolve_one(h, true)),
        };
        let start = range.start;
        if let Err(i) = self.hops[range].binary_search_by(|h| cmp_ts_desc(&decode(h), &hop)) {
            self.hops.insert(start + i, AdjHop::from(hop));
            self.absent = hop_count(absent + usize::from(hop.ts.is_none()));
            crate::memory::fit_hops_reserved(&mut self.hops);
        }
    }

    /// Note the next pass's baseline — the one derivation of the hold: a
    /// second pass at the same length, and 0 never holds (no non-empty
    /// chunk equals it), so a reset to 0 clears both. `len` is
    /// `arena::hop_count`-bounded.
    fn set_baseline(&mut self, len: usize) {
        let len = hop_count(len);
        self.held = len != 0 && self.noted_len == len;
        self.noted_len = len;
    }

    /// Whether the chunk is stability-eligible: at or above the stability
    /// floor, at the length the previous pass noted, and held across a
    /// second pass. The due rule's below-knee arm and the fold's below-floor
    /// guard read this one fact, so a chunk the pass marked due for its
    /// held length is never turned back at the guard.
    fn stability_due(&self) -> bool {
        self.hops.len() >= STABILITY_SEAL_FLOOR
            && self.noted_len as usize == self.hops.len()
            && self.held
    }

    /// Whether this chunk is in the adaptive floor's band: the floor gates
    /// it (no sealed hop stream to ratio against), and it sits at or above
    /// the stability floor — a shorter chunk's baseline could never be
    /// read, so it takes none — and below the knee.
    /// [`TypedAdj::has_fold_work`] selects a node by this predicate and
    /// [`TypedAdj::note_stable`] notes by it — one spelling, so the pass's
    /// selector and the set it notes cannot drift apart.
    fn in_stability_band(&self, sealed_len: usize) -> bool {
        sealed_len == 0
            && self.hops.len() >= STABILITY_SEAL_FLOOR
            && self.hops.len() < COMPACTION_DELTA_FLOOR
    }

    /// Whether the floor gate admits this chunk's fold — the chunk has no
    /// sealed hop stream to ratio against, and it folds rather than waits:
    /// at the knee's [`COMPACTION_DELTA_FLOOR`], or at the adaptive
    /// [`STABILITY_SEAL_FLOOR`] because its length held across two passes.
    /// The one spelling of the floor's admission: the due predicate's
    /// floor arm reads it as the reason a chunk is due, and the fold's
    /// action as the reason the fold merges instead of reclaiming
    /// tombstones.
    fn floor_admits_fold(&self) -> bool {
        self.hops.len() >= COMPACTION_DELTA_FLOOR || self.stability_due()
    }

    /// The chunk's hops with ts presence resolved, in chunk order.
    fn to_hops(&self) -> Vec<Hop> {
        (0..self.hops.len())
            .map(|i| resolve(&self.hops, self.absent, i))
            .collect()
    }

    /// Take the chunk's hops as presence-resolved values, resetting it to
    /// empty — the fold's move of the delta out of the chunk. The
    /// stability baseline stays: a fold the walls refuse hands the hops
    /// back and the next pass compares the same one.
    fn take_hops(&mut self) -> Vec<Hop> {
        let hops = self.to_hops();
        self.absent = 0;
        self.hops = Vec::new();
        hops
    }

    /// Install `hops` (which must be in `cmp_ts_desc` order, so the
    /// absent ones lead) as the chunk's storage, packing the presence
    /// boundary — the one place absence is encoded — and fitting the
    /// vector to the hop reservation. Every install (a chunk pushed, a
    /// fold's hand-back) comes through here, so no caller has to remember
    /// the fit and the reservation cannot drift from the charge.
    fn set_hops(&mut self, hops: Vec<Hop>) {
        let absent = hops.iter().take_while(|h| h.ts.is_none()).count();
        debug_assert!(
            !hops.iter().skip(absent).any(|h| h.ts.is_none()),
            "absent hops are the chunk's head"
        );
        self.absent = hop_count(absent);
        self.hops = hops.into_iter().map(AdjHop::from).collect();
        crate::memory::fit_hops_reserved(&mut self.hops);
    }
}

/// What a fold pass does with one selected chunk — the decision the
/// selection makes, handed to the fold so the two never re-derive it.
#[derive(Clone, Copy, Debug)]
enum FoldAction {
    /// Merge the chunk's delta into its sealed stream, reclaiming what the
    /// horizon frees.
    Fold,
    /// The below-floor zero-hop region: reclaim only the tombstones that
    /// name no position any more, the delta hops stay.
    Reclaim,
}

/// One chunk a fold pass takes: its type, and the action the fold takes on
/// it — the pair [`TypedAdj::due_chunks`] hands to
/// [`TypedAdj::fold_due`]. The fields are private: a candidate is a
/// decision token, read only by the selection that builds it and the fold
/// that consumes it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FoldCandidate {
    type_id: RelTypeId,
    action: FoldAction,
}

/// The action the fold takes on `chunk` at `horizon`, or `None` when the
/// chunk is not due (ADR-0551): a never-sealed chunk at the floor — the
/// knee's 32, or the adaptive [`STABILITY_SEAL_FLOOR`] for a chunk whose
/// length held across two passes — a delta past 25% of the sealed
/// hops, or a tombstone reclaimable at the GC horizon. One walk over the
/// chunk's sealed facts decides both, so due-ness and the action cannot
/// drift apart. A free function because it reads the chunk and the sealed
/// region together: the chunk's own policies stay self-only
/// ([`DeltaChunk::floor_admits_fold`]), the region-aware ones live with
/// [`TypedAdj`]'s.
fn due_action(
    chunk: &DeltaChunk,
    sealed: Option<SealedRegion<'_>>,
    horizon: u64,
) -> Option<FoldAction> {
    let type_id = chunk.type_id;
    let delta = chunk.hops.len();
    if let Some(region) = sealed {
        if region.has_chunk(type_id) {
            // A tombstone reclaimable at the horizon folds, a zero-hop
            // chunk's too: nothing else would ever reclaim it. A zero-hop
            // region the floor does not admit has no stream to merge, so
            // its reclaim is the fold's only work — the one Reclaim.
            if region.reclaimable(type_id, horizon) {
                let sealed_len = region.chunk_len(type_id);
                return Some(if sealed_len == 0 && !chunk.floor_admits_fold() {
                    FoldAction::Reclaim
                } else {
                    FoldAction::Fold
                });
            }
            let len = region.chunk_len(type_id);
            if len > 0 {
                return (delta * 4 > len).then_some(FoldAction::Fold);
            }
        }
    }
    // No chunk, or a zero-hop one (a never-sealed type that only recorded
    // a tombstone): the floor still gates the first seal (the ratio
    // against 0 sealed hops would seal every later hop on its own).
    chunk.floor_admits_fold().then_some(FoldAction::Fold)
}

/// The tombstones that still name a position, as the fold's two arms read
/// them: one whose id is in the sealed stream, or a delete's whose live
/// delta hop it will hide once that hop folds in. The reclaim arm passes an
/// empty sealed set — nothing is sealed for a type it reclaims — which
/// leaves exactly its own rule.
fn live_tombstones(
    tombstones: Vec<Tombstone>,
    sealed_ids: &UsedSet,
    delta_ids: &UsedSet,
) -> Vec<Tombstone> {
    tombstones
        .into_iter()
        .filter(|t| {
            sealed_ids.contains(&t.id) || (t.deleted.is_some() && delta_ids.contains(&t.id))
        })
        .collect()
}

/// Heap of one node's adjacency chunks and hop buffers — beside the two
/// strides it prices. The chunk-vector header is the id slot (ADR-0532),
/// so it is not charged again here. The chunk stride is the delta chunk
/// header — `type_id` plus the ts-presence boundary in the old
/// `(u32, Vec)` tuple's padding — so presence costs no entry bytes; the
/// hop stride is the raw 16-byte [`AdjHop`] at the hop reservation's
/// [`crate::memory::hops_reserved_len`] quantum (ADR-0658), the same
/// policy the chunk's fit applies.
pub(crate) fn adjacency_bytes(chunk_hops: impl Iterator<Item = usize>) -> u64 {
    let chunk_stride = size_of::<DeltaChunk>() as u64;
    let hop_stride = size_of::<AdjHop>() as u64;
    let mut chunks = 0usize;
    let mut hop_bytes = 0u64;
    for n in chunk_hops {
        chunks += 1;
        hop_bytes += crate::memory::vec_heap_hops(n, hop_stride);
    }
    crate::memory::vec_heap(chunks, chunk_stride) + hop_bytes
}

/// Per-node typed adjacency chunks (ADR-0031 / ADR-0033). Superset lists.
/// Each chunk is `ts` DESC with missing integer `ts` first (ADR-0035);
/// equal-`ts` hops are newest relationship first (ADR-0203 — see
/// `cmp_ts_desc`).
///
/// `chunks` is the live delta: inserts and repositions touch only it, at the
/// sorted-insert cost. A folded chunk's compressed immutable hop stream and
/// versioned tombstones live in the `Graph`-level [`SealedRegion`] side
/// table (ADR-0551 / ADR-0599), keyed by the same node and direction; the
/// delta entry stays (an empty hop vector) so the type keeps its first-seen
/// iteration slot. A read merges delta first, then the sealed stream, both
/// in `cmp_ts_desc` order.
#[derive(Clone, Debug, Default)]
pub(crate) struct TypedAdj {
    pub chunks: Vec<DeltaChunk>,
}

impl TypedAdj {
    /// `type_id`'s sealed hop count — `0` when the node holds no sealed
    /// region: the one spelling of the absence contract.
    fn sealed_len(sealed: Option<SealedRegion<'_>>, type_id: RelTypeId) -> usize {
        sealed.map_or(0, |s| s.chunk_len(type_id))
    }

    /// Whether this delta holds no chunk at all — one spelling of the
    /// per-node emptiness predicate that decides whether a node keeps an
    /// entry in a table (the sealed half is the arena span's `len == 0`).
    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub(crate) fn insert(&mut self, type_id: RelTypeId, rid: RelId, ts: Option<i64>) {
        let hop = Hop { ts, id: rid };
        if let Some(c) = self.chunk_mut(type_id) {
            c.insert_hop(hop);
        } else {
            self.push_chunk(type_id, vec![hop]);
        }
    }

    /// Append a whole chunk for `type_id`, fitting the chunk vector to its
    /// reserved capacity (the hop vector is [`DeltaChunk::set_hops`]'s).
    /// The one place a chunk is installed as a unit: [`Self::insert`]'s
    /// create arm and [`Self::from_runs`] both land here, so the chunk
    /// shape — appended in first-seen order, hops reserved — has one owner.
    fn push_chunk(&mut self, type_id: RelTypeId, hops: Vec<Hop>) {
        let mut chunk = DeltaChunk::empty(type_id);
        chunk.set_hops(hops);
        self.install_chunk(chunk);
    }

    /// Append `chunk`, fitting the chunk vector to its reserved capacity.
    fn install_chunk(&mut self, chunk: DeltaChunk) {
        self.chunks.push(chunk);
        crate::memory::fit_reserved(&mut self.chunks);
    }

    /// Assemble a node's chunks wholesale from one run per type: each run
    /// carries the type id and its hops — at least one, the precondition
    /// the key derivation below asserts — in any order. The chunk-order
    /// key — the rel id that first created that type's chunk — is derived
    /// here from the hops, never trusted from the caller; each run's hops
    /// are sorted `cmp_ts_desc` and the chunks follow that first rel id,
    /// the shape the incremental [`Self::insert`] path leaves for the same
    /// hops, so a graph rebuilt wholesale and one built by inserts are the
    /// same adjacency.
    ///
    /// The build's own seal gate (ADR-0599 / ADR-0608), horizon 0: a run
    /// of at least [`RESTORE_SEAL_HOPS`] hops is handed sorted to `seal`
    /// in chunk order, and when `seal` took it (`true`) the hops live in
    /// the sealed stream and the chunk stays as an empty slot, keeping
    /// the type's iteration position. A shorter run, or one `seal`
    /// refuses at a tier wall, stays delta.
    pub(crate) fn from_runs(
        runs: impl IntoIterator<Item = (RelTypeId, Vec<Hop>)>,
        mut seal: impl FnMut(RelTypeId, &[Hop]) -> bool,
    ) -> Self {
        let mut runs: Vec<(RelId, RelTypeId, Vec<Hop>)> = runs
            .into_iter()
            .map(|(type_id, hops)| {
                let first = hops.iter().map(|hop| hop.id).min().expect("a run has hops");
                (first, type_id, hops)
            })
            .collect();
        runs.sort_unstable_by_key(|&(first, _, _)| first);
        let mut typed = Self::default();
        for (_, type_id, mut hops) in runs {
            debug_assert!(
                !typed.chunks.iter().any(|c| c.type_id == type_id),
                "one run per type"
            );
            hops.sort_unstable_by(cmp_ts_desc);
            if hops.len() >= RESTORE_SEAL_HOPS && seal(type_id, &hops) {
                typed.install_chunk(DeltaChunk::empty(type_id));
            } else {
                typed.push_chunk(type_id, hops);
            }
        }
        typed
    }

    pub(crate) fn floor_bytes(&self) -> u64 {
        adjacency_bytes(self.chunks.iter().map(|c| c.hops.len()))
    }

    pub(crate) fn reposition(
        &mut self,
        sealed: SealedRegion<'_>,
        type_id: RelTypeId,
        rid: RelId,
        ts: Option<i64>,
        xmax: u64,
    ) {
        // A sealed hop's old position is superseded first: it stays visible
        // to older snapshots through the versioned tombstone (ADR-0551).
        sealed.tombstone_deleted(type_id, rid, xmax, Supersede::Repositioned);
        // The remove-then-reinsert through the two hop policies: a chunk
        // the removal emptied is recreated by the insert below, so the
        // hop lands in a freshly ordered chunk either way.
        self.remove(Some(sealed), type_id, rid);
        self.insert(type_id, rid, ts);
    }

    /// Remove `rid`'s hop from `type_id`'s delta chunk, keeping the chunk's
    /// order and presence boundary, and drop the chunk when the hop was its
    /// last and no sealed stream covers the type — no phantom empty chunks
    /// for `out_chunks` / `hop_counts` to report (F-1-23). The GC's pruning
    /// arm (LABS-1116): a chain the version map no longer holds must leave
    /// adjacency too, or every later scan pays a `rels` map miss on the
    /// ghost hop. A missing hop is a no-op (the removal is idempotent by
    /// construction).
    pub(crate) fn remove(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
    ) {
        self.remove_inner(sealed, type_id, rid, true);
    }

    /// [`Self::remove`] that leaves the sealed region standing when the
    /// chunk empties (ADR-0850): the commit-time reclaim prunes the delta
    /// hop only — the tombstone the delete recorded names no position, so
    /// the fold drops it, and the region lives until then.
    pub(crate) fn remove_keep_region(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
    ) {
        self.remove_inner(sealed, type_id, rid, false);
    }

    /// Whether `rid`'s hop sits in `type_id`'s delta chunk — the admission
    /// estimate's residence probe for the reclaim refund (ADR-0850).
    pub(crate) fn chunk_contains(&self, type_id: RelTypeId, rid: RelId) -> bool {
        self.chunk_ref(type_id)
            .is_some_and(|c| c.hops.iter().any(|h| h.id == rid))
    }

    /// Whether every hop of `type_id` across both the delta chunk and `sealed`
    /// carries an integer `ts` (no missing or non-integer `ts`).
    pub(crate) fn all_ts_present(
        &self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
    ) -> bool {
        self.chunk_ref(type_id).is_none_or(|c| c.absent_len() == 0)
            && sealed.is_none_or(|r| r.chunk_all_ts_present(type_id))
    }

    fn remove_inner(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
        drop_region: bool,
    ) {
        let Some(ci) = self.chunks.iter().position(|c| c.type_id == type_id) else {
            return;
        };
        let removed = self.chunks[ci].remove_hop(rid);
        // The sealed *stream* holds the slot, not the sealed region: a
        // zero-hop chunk (a never-sealed type that only recorded a tombstone)
        // covers no hop, so the type's slot goes as it did before the
        // tombstone existed. The drop runs whether this remove took the
        // last hop or the commit-time reclaim beat it to the hop
        // (ADR-0850): a chunk left empty covers nothing, and a zero-hop
        // region beside it holds only tombstones whose hops are gone.
        // `drop_region` decides the region: the GC takes it, the reclaim
        // keeps it for the fold's region-only visit arm.
        if self.chunks[ci].hops.is_empty()
            && Self::sealed_len(sealed, type_id) == 0
            && (removed || drop_region)
        {
            self.chunks.remove(ci);
            if drop_region {
                if let Some(sealed) = sealed {
                    // The drop arm appends no stream: the walls never refuse it.
                    sealed.put_chunk(type_id, &[], Vec::new());
                }
            }
        }
    }

    pub(crate) fn flatten(&self, sealed: Option<SealedRegion<'_>>) -> Vec<RelId> {
        // PHYSICAL_READ_TS (0) hides nothing: a tombstone's xmax is always
        // ≥ 1, so this is the raw physical adjacency in merged order.
        let mut ids = Vec::new();
        self.for_each_hop(sealed, PHYSICAL_READ_TS, |hop| ids.push(hop.id));
        ids
    }

    /// `type_id`'s delta hops with ts presence resolved — the read shape
    /// the assertions compare against; iteration proper goes through
    /// [`Self::for_each_hop_of`], which merges the sealed tier.
    #[cfg(test)]
    pub(crate) fn chunk_hops(&self, type_id: RelTypeId) -> Vec<Hop> {
        self.chunk_ref(type_id)
            .map_or_else(Vec::new, DeltaChunk::to_hops)
    }

    fn chunk_ref(&self, type_id: RelTypeId) -> Option<&DeltaChunk> {
        self.chunks.iter().find(|c| c.type_id == type_id)
    }

    /// Delta hops of `type_id` without consulting the sealed tier.
    #[inline]
    pub(crate) fn delta_len(&self, type_id: RelTypeId) -> usize {
        self.chunk_ref(type_id).map_or(0, |c| c.hops.len())
    }

    /// Delta plus sealed hops of `type_id` — the degree/estimate length.
    pub(crate) fn total_len(&self, sealed: Option<SealedRegion<'_>>, type_id: RelTypeId) -> usize {
        self.delta_len(type_id) + Self::sealed_len(sealed, type_id)
    }

    /// Delta plus sealed hops of `type_id` under a caller-held [`super::ArenaReadGuard`].
    #[inline]
    pub(crate) fn total_len_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        type_id: RelTypeId,
    ) -> usize {
        self.delta_len(type_id) + arena.chunk_len(node, type_id)
    }

    /// Total delta plus sealed hops across every chunk under a caller-held [`super::ArenaReadGuard`].
    #[inline]
    pub(crate) fn all_chunks_len_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
    ) -> usize {
        self.chunks
            .iter()
            .map(|c| c.hops.len() + arena.chunk_len(node, c.type_id))
            .sum()
    }

    /// Every chunk's type id with its live delta and sealed hop counts, in
    /// first-seen type order: the one per-chunk length pass. A folded chunk
    /// reports its delta (empty) and sealed tier separately; [`Self::total_len`]
    /// is the per-type twin.
    pub(crate) fn chunk_lens<'a>(
        &'a self,
        sealed: Option<SealedRegion<'a>>,
    ) -> impl Iterator<Item = (RelTypeId, usize, usize)> + 'a {
        self.chunks
            .iter()
            .map(move |c| (c.type_id, c.hops.len(), Self::sealed_len(sealed, c.type_id)))
    }

    /// Visit `type_id`'s merged hop stream at read timestamp `ts`: delta
    /// first, then the sealed stream, in `cmp_ts_desc` order, with the sealed
    /// hops a tombstone hides at `ts` dropped.
    pub(crate) fn for_each_hop_of(
        &self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        visit_chunk(self.chunk_ref(type_id), sealed, type_id, ts, &mut f);
    }

    /// Visit every chunk's merged hop stream in first-seen type order.
    pub(crate) fn for_each_hop(
        &self,
        sealed: Option<SealedRegion<'_>>,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        for chunk in &self.chunks {
            visit_chunk(Some(chunk), sealed, chunk.type_id, ts, &mut f);
        }
    }

    /// Visit `type_id`'s merged hop stream at `ts` under a caller-held
    /// [`super::ArenaReadGuard`].
    pub(crate) fn for_each_hop_of_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        type_id: RelTypeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        merge_chunk(
            self.chunk_ref(type_id),
            &arena.visible_hops(node, type_id, ts),
            &mut f,
        );
    }

    /// Visit every chunk's merged hop stream at `ts` under a caller-held
    /// [`super::ArenaReadGuard`].
    pub(crate) fn for_each_hop_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        for chunk in &self.chunks {
            merge_chunk(
                Some(chunk),
                &arena.visible_hops(node, chunk.type_id, ts),
                &mut f,
            );
        }
    }

    /// The chunks the pass folds at `horizon`, each with the action the
    /// fold takes on it. The caller takes the node's sealed region only
    /// when this is non-empty, so a node that never folds has no entry.
    pub(crate) fn due_chunks(
        &self,
        sealed: Option<SealedRegion<'_>>,
        horizon: u64,
    ) -> Vec<FoldCandidate> {
        self.chunks
            .iter()
            .filter_map(|c| {
                due_action(c, sealed, horizon).map(|action| FoldCandidate {
                    type_id: c.type_id,
                    action,
                })
            })
            .collect()
    }

    /// Note every banded chunk's current length as its stability baseline —
    /// the value the next pass's [`due_action`] compares against; the hold
    /// against the previous note is [`DeltaChunk::set_baseline`]'s own
    /// derivation. A chunk outside the band (ratio-gated, empty, or at the
    /// knee) needs no baseline.
    pub(crate) fn note_stable(&mut self, sealed: Option<SealedRegion<'_>>) {
        for chunk in &mut self.chunks {
            let sealed_len = Self::sealed_len(sealed, chunk.type_id);
            if chunk.in_stability_band(sealed_len) {
                chunk.set_baseline(chunk.hops.len());
            }
        }
    }

    /// Whether this node has anything to do at `horizon`: chunks the fold
    /// would take, or stability baselines to note — the one spelling of the
    /// pass's visit rule, so the graph side only asks and walks. One
    /// non-allocating walk: the candidates themselves are produced once,
    /// under the write guard, by [`Self::fold_at`].
    pub(crate) fn has_fold_work(&self, sealed: Option<SealedRegion<'_>>, horizon: u64) -> bool {
        self.chunks.iter().any(|c| {
            due_action(c, sealed, horizon).is_some()
                || c.in_stability_band(Self::sealed_len(sealed, c.type_id))
        })
    }

    /// The node's whole fold pass at `horizon`, under the caller's write
    /// guard: select, fold, then note the survivors' lengths — the value
    /// the next pass's adaptive floor reads.
    pub(crate) fn fold_at(&mut self, sealed: SealedRegion<'_>, horizon: u64) {
        let candidates = self.due_chunks(Some(sealed), horizon);
        self.fold_due(sealed, &candidates, horizon);
        self.note_stable(Some(sealed));
    }

    /// Fold the selected chunks. Returns whether anything was folded.
    fn fold_due(
        &mut self,
        sealed: SealedRegion<'_>,
        candidates: &[FoldCandidate],
        horizon: u64,
    ) -> bool {
        let mut changed = false;
        for candidate in candidates {
            // A selected chunk is still there when its turn comes:
            // `fold_chunk` removes only the chunk it just folded, and the
            // selection holds each type id once.
            let ci = self
                .chunks
                .iter()
                .position(|c| c.type_id == candidate.type_id)
                .expect("a selected chunk is still present");
            // The action dispatch happens where it is held: the reclaim is
            // the sibling method's whole work and runs before any take, the
            // fold has no early arm of its own.
            changed |= match candidate.action {
                FoldAction::Reclaim => self.reclaim_orphans(sealed, ci),
                FoldAction::Fold => self.fold_chunk(sealed, ci, horizon),
            };
        }
        changed
    }

    /// Fold the chunk at `ci` into its sealed stream. An empty delta with
    /// no reclaimable tombstone is a true no-op (no re-encode, ADR-0551).
    fn fold_chunk(&mut self, sealed: SealedRegion<'_>, ci: usize, horizon: u64) -> bool {
        // The chunk's own header, read once: the delta writes go through
        // `ci` and the sealed ones through this type id, so the two can
        // never name different types.
        let type_id = self.chunks[ci].type_id;
        let mut delta = self.chunks[ci].take_hops();
        // `decoded` and `tombstones` answer empty for a type with no sealed
        // entry, so the absence contract needs no branch here.
        let (mut hops, tombstones) = (sealed.decoded(type_id), sealed.tombstones(type_id));

        if hops.is_empty() && delta.is_empty() && tombstones.is_empty() {
            return false;
        }
        let (sealed_hops, sealed_tombstones) = (hops.len(), tombstones.len());
        let kept = reclaim(&mut hops, &mut delta, tombstones, horizon);
        let sealed_ids: UsedSet = hops.iter().map(|h| h.id).collect();
        let delta_ids: UsedSet = delta.iter().map(|h| h.id).collect();
        let kept = live_tombstones(kept, &sealed_ids, &delta_ids);
        // A tombstone whose sealed stamp is below its delete stamp cannot
        // fold with the id's live delta hop: it would hide the hop from
        // every reader at or after the sealed stamp, and a reader between
        // the two stamps still needs it. That is a reposition (no delete
        // stamp), or a delete that followed one. A delete that superseded
        // the sealed position itself hides the hop no earlier than its own
        // delete, so the hop folds in under its tombstone (and the reclaim
        // drops both at the horizon).
        let reclaimed = hops.len() != sealed_hops || kept.len() != sealed_tombstones;
        if kept
            .iter()
            .any(|t| t.deleted != Some(t.xmax) && delta_ids.contains(&t.id))
        {
            // The reclaim still applies to the sealed stream; only the delta
            // hop waits for its own delete stamp, so its hops stay delta.
            let written = reclaimed && sealed.put_chunk(type_id, &hops, kept);
            self.chunks[ci].set_hops(delta);
            return written;
        }
        hops.extend_from_slice(&delta);
        hops.sort_unstable_by(cmp_ts_desc);
        if !sealed.put_chunk(type_id, &hops, kept) {
            // The walls refused the append (ADR-0599): the sealed stream is
            // untouched, and `hops` carries its old hops merged in, so the
            // delta goes back exactly as it came — never re-derived from
            // the merged list, which would duplicate the sealed hops.
            self.chunks[ci].set_hops(delta);
            return false;
        }
        if hops.is_empty() {
            // Fully reclaimed: the layout does not depend on when the fold
            // fired, and the type's iteration slot goes with it.
            self.chunks.remove(ci);
        } else {
            // The fold consumed the chunk's hops into the sealed stream, so
            // its stability baseline — the noted length and its hold — goes
            // with them: a chunk that grows again starts unnoted and must
            // hold its new length across two passes before it seals on
            // stability.
            self.chunks[ci].set_baseline(0);
        }
        true
    }

    /// The reclaim arm's work ([`FoldAction::Reclaim`]): a zero-hop region
    /// is a never-sealed type that only recorded tombstones, so below the
    /// floor the fold is the reclaim of the tombstones that name no
    /// position any more — a hop the chain GC already pruned — and the
    /// region goes with the last one. The delta hops stay in the chunk,
    /// read in place: this arm never takes them.
    fn reclaim_orphans(&mut self, sealed: SealedRegion<'_>, ci: usize) -> bool {
        let type_id = self.chunks[ci].type_id;
        let tombstones = sealed.tombstones(type_id);
        let sealed_tombstones = tombstones.len();
        let delta_ids: UsedSet = self.chunks[ci].hops.iter().map(|h| h.id).collect();
        // Nothing is sealed for this type, so only a delete's tombstone can
        // still name a position.
        let kept = live_tombstones(tombstones, &UsedSet::default(), &delta_ids);
        if kept.len() == sealed_tombstones {
            // Nothing to reclaim: the region stays exactly as it was.
            return false;
        }
        sealed.put_chunk(type_id, &[], kept)
    }

    /// The mut twin of [`Self::chunk_ref`] — the one find-chunk spelling the
    /// in-place hop policies (`insert`, `reposition`) route through.
    fn chunk_mut(&mut self, type_id: RelTypeId) -> Option<&mut DeltaChunk> {
        self.chunks.iter_mut().find(|c| c.type_id == type_id)
    }
}

fn visit_chunk(
    delta: Option<&DeltaChunk>,
    sealed: Option<SealedRegion<'_>>,
    type_id: RelTypeId,
    ts: u64,
    f: &mut impl FnMut(Hop),
) {
    // A missing delta chunk is the empty hop slice and a missing sealed
    // region the empty sealed stream — the one merge, against nothing,
    // with the chunk passed whole so its boundary never travels split.
    match sealed {
        Some(region) => merge_chunk(delta, &region.visible_hops(type_id, ts), &mut *f),
        None => merge_chunk(delta, &[], &mut *f),
    }
}

/// OpenCypher: NULL ranks after NUMBER in ASC, so first in DESC.
/// The `RelId` tie-break is DESCENDING (newest first): Neo4j inserts a new
/// relationship at the head of the node's relationship chain, so reference
/// expansions — and therefore its shortestPath tie-breaks and the row order
/// behind aggregation ties — see the newest relationship first (ADR-0203,
/// LABS-255/LABS-258).
pub(crate) fn cmp_ts_desc(a: &Hop, b: &Hop) -> std::cmp::Ordering {
    match (a.ts, b.ts) {
        (None, None) => b.id.cmp(&a.id),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(ta), Some(tb)) => tb.cmp(&ta).then(b.id.cmp(&a.id)),
    }
}

#[cfg(test)]
mod tests;
