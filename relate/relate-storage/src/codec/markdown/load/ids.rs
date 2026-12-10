//! The load path's identity resolution (ADR-0406 §4/§5): the stable-id
//! restoration from the sidecar manifest, and the link pass that
//! resolves targets — materializing stub nodes — while it restores or
//! assigns relationship ids.
//!
//! Extracted from `load.rs` (the no-1k-line rule, LABS-311), mirroring
//! how `load/tests.rs` sits beside it: the orchestrator keeps the
//! frontmatter classification, the parse/canonicalize passes, the
//! embeddings, and the expectation recording; this module owns the two
//! halves of the stable-id contract (nodes and relationships) and the
//! target resolution between them.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Error, Node, Relationship, Result, Value};
use relate_markdown as md;

use super::super::super::convert::props_from_cypher_json;
use super::super::super::model::INSTALL_SLICE_ROWS;
use super::super::super::sidecar::{file_name, IdAssigner, IdKind};
use super::super::label_keys::{claim_identity, ClaimTable};
use super::super::record::VaultManifest;
use super::super::{rel_identity, vault_key, DEFAULT_KEY_PROPERTY};
use super::ParsedFile;
use relate_markdown::fold_case;

/// The stable-id assignment's own state: the node side's
/// [`IdAssigner`] — every canonical key's id and the one "next free
/// id" fact every consumer reads — and the two link-resolution indexes
/// (the short-form candidate index, the full-form fold index). The
/// tables cannot desync by construction: every key insertion goes
/// through [`IdAssignment::index`] from the two assignments, the
/// id map is read through [`IdAssignment::ids`], and the allocator head
/// is read through [`IdAssignment::next_fresh_id`].
pub(super) struct IdAssignment {
    nodes: IdAssigner,
    short_links: ShortLinkIndex,
    /// fold(vault key) → the first-registered key of that fold — the
    /// full-form link pass resolves a case- or normalization-variant
    /// key spelling through it (the vault's one identity relation,
    /// ADR-0406 §2 + ADR-0647) instead of an exact match, so a variant
    /// link resolves to the existing node and never stubs a duplicate.
    by_fold: BTreeMap<String, String>,
}

impl IdAssignment {
    /// The id map's read view — the load's node pass resolves ids
    /// through it; insertion is [`Self::assign`]'s alone.
    pub(super) fn ids(&self) -> &BTreeMap<String, i64> {
        self.nodes.ids()
    }

    /// The id map's by-value handoff: the load's expectation recording
    /// takes ownership of the restored ids — the sidecar's next image.
    pub(super) fn into_ids_by_key(self) -> BTreeMap<String, i64> {
        self.nodes.into_ids()
    }

    /// The allocator head's read view — the one "next free id" fact
    /// the load's expectation recording and the graph's id floor
    /// read. The head advances only through [`Self::assign`].
    pub(super) fn next_fresh_id(&self) -> i64 {
        self.nodes.next_id()
    }

    /// The one key insertion: a key takes its restored id (or the next
    /// fresh one) through the shared assigner and enters both link
    /// indexes together, so the tables cannot desync.
    fn assign(&mut self, restored: Option<i64>, key: &str) -> Result<i64> {
        let id = self.nodes.assign(restored, key)?;
        self.index(key);
        Ok(id)
    }

    /// Hand a key the next fresh id (or the one it already holds) — the
    /// stub materialization's assignment, which restores nothing and so
    /// cannot meet the manifest invariant.
    fn assign_fresh(&mut self, key: &str) -> i64 {
        let id = self.nodes.assign_fresh(key);
        self.index(key);
        id
    }

    /// Enter an assigned key into both link indexes — idempotent (a set
    /// insert and a first-wins fold entry), so a repeat assignment of
    /// the same key leaves no stale or duplicate group entry.
    fn index(&mut self, key: &str) {
        self.short_links.insert(key);
        self.by_fold
            .entry(fold_case(key))
            .or_insert_with(|| key.to_string());
    }

    /// The fold-keyed registration query the full-form arms ask — the
    /// short-form side's [`ShortLinkIndex::candidates`] contract over
    /// whole keys: the canonical key and its id when a registered key
    /// folds to this one, `None` when nothing is registered under the
    /// fold (a genuinely novel name). The hit's id is the id map's by
    /// construction — [`Self::assign`] fills the fold index and the id
    /// map together — so the caller asks one question and never a
    /// follow-up lookup.
    fn registered_under_fold(&self, key: &str) -> Option<(String, i64)> {
        let canonical = self.by_fold.get(&fold_case(key))?;
        let id = self
            .nodes
            .assigned(canonical)
            .expect("assign fills the id map and the fold index together");
        Some((canonical.clone(), id))
    }
}

/// Restore the stable node ids from the sidecar
/// manifest's map so id-based WAL replay after a checkpoint addresses
/// the same nodes the writes named; a first (bootstrap) load assigns
/// them in deterministic path order.
pub(super) fn restore_ids(parsed: &[ParsedFile], manifest: &VaultManifest) -> Result<IdAssignment> {
    let mut ids = IdAssignment {
        nodes: IdAssigner::new(IdKind::Node, manifest.next_node_id)?,
        short_links: ShortLinkIndex::default(),
        by_fold: BTreeMap::new(),
    };
    for file in parsed {
        ids.assign(manifest.node_ids.get(&file.key).copied(), &file.key)?;
    }
    Ok(ids)
}

/// The walked-label index (ADR-0406 §2): the two distinct facts the
/// full-form target resolution consults — which label folds some node
/// carries as its **primary** label (with the canonical spelling: the
/// `Label/<key>` namespace that owns node identity), and which folds
/// are carried as **extra** labels (with the substituting primary of
/// the first file in walk order, the secondary-label mapping §2
/// defines). The two are never one map: a label that real nodes carry
/// as primary while other, earlier-sorted files carry it as extra (the
/// converted vault's `Source`, claimed by `Draft`-primary files) must
/// resolve at its own namespace, never be hijacked by the substitution
/// (REL8-2039 — every `[[Source/…]]` link in the vault silently
/// resolved into the `Draft/` namespace and the checkpoint rewrote the
/// files to match, making container rewires lossy).
///
/// `primary` is the canonicalization pass's own fold→canonical-label
/// table, handed over by [`super::parse_and_canonicalize_files`] — the
/// walked-label fact's one home, never re-derived by re-folding the
/// files here; this index adds only `secondary`, the extra-label
/// claims the canonicalization pass does not see.
struct WalkedLabelIndex<'a> {
    /// fold → the canonical spelling of a label some node carries as
    /// primary (the identity-owning namespace) — the canonicalization
    /// pass's own table, borrowed, never re-derived here.
    primary: &'a BTreeMap<String, String>,
    /// fold → the substituting primary of the first file carrying the
    /// label as an extra label (§2's secondary-label mapping).
    secondary: BTreeMap<String, String>,
}

impl<'a> WalkedLabelIndex<'a> {
    /// One pass over the canonical vault's extra labels — the primary
    /// table is the bundle's own canonicalization table, borrowed
    /// as-is; this construction claims only the secondary folds. The
    /// resolution's fixed order — primary namespace first, substitution
    /// only for a fold no node claims as primary — is what keeps the
    /// two tables from becoming one.
    fn of(canonical: &'a super::CanonicalVault) -> Self {
        let mut index = WalkedLabelIndex {
            primary: &canonical.label_folds,
            secondary: BTreeMap::new(),
        };
        for file in &canonical.files {
            for label in &file.doc.extra_labels {
                index
                    .secondary
                    .entry(fold_case(label))
                    .or_insert_with(|| file.label.clone());
            }
        }
        index
    }
}

/// The link pass's stub record (ADR-0806's enforced-set input): the
/// labels the pass materialized a stub under — each with the key
/// property its stub carries — and the stub identities under the
/// vault's one claim relation. The label-key rule's second load stage
/// ([`super::label_keys::enforce_stub_label_keys`]) consults it once
/// the pass is done: a claim whose label folds to a walked directory
/// was enforced one pass earlier, a claim whose label this record
/// carries enforces against the stub's own key, and a label in
/// neither is a forward declaration. The maps are private and
/// [`StubCarriers::carried`] the only writer, mirroring
/// [`IdAssignment`]'s one-writer shape, so the record cannot desync
/// from the stub rows the pass installs.
pub(super) struct StubCarriers {
    /// fold → the stub's label spelling and the key property the stub
    /// carries — the record [`stub_row`] itself resolved, never a
    /// second spelling of that choice. First stub wins: fold-variant
    /// stub spellings are one namespace, keyed by its first carrier.
    labels: BTreeMap<String, (String, String)>,
    /// The stub identities → the stub node's id, the duplicate
    /// refusal's first carrier.
    identities: ClaimTable<i64>,
}

impl StubCarriers {
    /// The stub-carried label under a fold: its spelling and the key
    /// property its stub carries — the second load stage's per-claim
    /// lookup, never a second map beside the record.
    pub(super) fn label_carrier(&self, folded: &str) -> Option<(&str, &str)> {
        self.labels
            .get(folded)
            .map(|(label, key)| (label.as_str(), key.as_str()))
    }

    /// The stub node holding an identity — the duplicate refusal's
    /// first carrier, rendered through the one designation.
    pub(super) fn identity_of(&self, identity: &(String, String)) -> Option<i64> {
        self.identities.get(identity).copied()
    }

    /// One materialized stub's registration — [`stub_row`] is the only
    /// call site, so the table and the stub row cannot disagree.
    fn carried(&mut self, label: &str, key_name: &str, name: &str, id: i64) {
        self.labels
            .entry(fold_case(label))
            .or_insert_with(|| (label.to_string(), key_name.to_string()));
        let previous = self.identities.insert(claim_identity(label, name), id);
        debug_assert!(
            previous.is_none(),
            "the resolver stubs a novel identity once"
        );
    }
}

/// A resolved full-form target (ADR-0406 §4): the existing node, or
/// the not-yet-materialized stub — a real node with the link's label
/// and key value, ready to be filled in (Obsidian's
/// click-to-create). The invariant "fresh target = stub row" is the
/// type's two variants, never a nullable channel beside an id.
enum ResolvedTarget {
    Existing { key: String, id: i64 },
    Stub { key: String, node: Node },
}

/// One namespace resolution step — the mechanics every arm of
/// [`resolve_full_target`] shares: the target key under `namespace`,
/// resolved through the vault's one identity relation (the fold), as
/// the registered canonical key and its id when the pass already holds
/// that key (a walked file or an earlier link's stub) — `None` when
/// the name is novel. The resolution stays a pair: matched-vs-novel is
/// the caller's decision (the miss arms stub, the substitution arm
/// falls through), never a second discrimination inside the helper.
fn resolve_at(ids: &IdAssignment, namespace: &str, key: &str) -> Option<(String, i64)> {
    ids.registered_under_fold(&vault_key(namespace, key))
}

/// The resolve-or-stub step the two miss arms share: the target key
/// under `namespace` when the pass already holds it, else the §4 stub
/// materialized under that same label — the one home of the decision,
/// so neither miss arm can stub a name [`resolve_at`] can find. Every
/// stub materialized here records itself in the pass's stub table.
fn resolve_or_stub(
    keys: &BTreeMap<String, String>,
    ids: &mut IdAssignment,
    stubs: &mut StubCarriers,
    namespace: &str,
    key: &str,
) -> ResolvedTarget {
    resolve_at(ids, namespace, key).map_or_else(
        || stub_row(keys, ids, stubs, namespace, key),
        |(key, id)| ResolvedTarget::Existing { key, id },
    )
}

/// Resolve a full-form link target (ADR-0406 §2/§4), three policies
/// over the shared steps ([`resolve_at`], [`resolve_or_stub`]): the
/// named label's **own namespace** first — `[[Label/<key>]]` names the
/// `Label/` directory, which owns node identity, so when a walked node
/// carries the label as primary (fold-matched, canonical spelling) the
/// link resolves there and never leaves it; then, only for a label no
/// node carries as primary, §2's secondary substitution to the primary
/// of the first file carrying it as extra; the miss arms —
/// own-namespace and named-label alike — materialize a stub under the
/// **named** label (§4: the stub's label comes from the wikilink),
/// never under a substituted primary, and only after [`resolve_at`]
/// proved the name novel: a repeated link to the same
/// not-yet-existing target resolves to the first stub instead of
/// stubbing a second node under the same key. The ladder always
/// answers, so the return is the target itself, no error channel. The
/// stub row is returned to the caller's batch, not installed inline:
/// nothing in this pass reads installed rows, so the slices install
/// whole. Every stub the ladder materializes records itself in
/// `stubs`, the label-key rule's second stage reading it after the
/// pass.
fn resolve_full_target(
    keys: &BTreeMap<String, String>,
    ids: &mut IdAssignment,
    stubs: &mut StubCarriers,
    labels: &WalkedLabelIndex,
    label: &str,
    key: &str,
) -> ResolvedTarget {
    // The link label's one identity fold — both table lookups consult
    // it, computed once.
    let folded = fold_case(label);
    // The named label's own namespace: a walked primary label owns its
    // directory's identity, and an extra-label claim on an
    // earlier-sorted file must not redirect it.
    if let Some(named) = labels.primary.get(&folded) {
        return resolve_or_stub(keys, ids, stubs, named, key);
    }
    // A label no node carries as primary is a secondary label: §2's
    // substitution resolves it at the primary path of the first file
    // carrying it. A miss falls through — the stub belongs to the named
    // label, not the substituted one.
    if let Some((target_key, id)) = labels
        .secondary
        .get(&folded)
        .and_then(|primary| resolve_at(ids, primary, key))
    {
        return ResolvedTarget::Existing {
            key: target_key,
            id,
        };
    }
    // The named label, raw: the fold resolves case- and
    // normalization-variant spellings, and a hit returns the
    // registered canonical key — composition belongs to the stub
    // alone, where the spelling is written. A hit is the pass's own
    // earlier stub for the same wikilink; the miss is the novel name
    // §4 materializes.
    resolve_or_stub(keys, ids, stubs, label, key)
}

/// The label-key rule's link half (ADR-0806), one named step beside
/// the resolution ladder: a full-form target onto an identity a walked
/// file claims as an extra label refuses, naming the link's file and
/// the claimer — never stubbing a second carrier over the claim. Only
/// a claim refuses: a directory file's identity is the primary
/// namespace the ladder below resolves, and every claim colliding with
/// a directory file was refused one pass earlier (the label-key
/// pass), so the ladder's primary arm alone can reach a claim this
/// check guards. The ladder's documented contract is no error channel
/// — which is why this check sits beside it, not inside it.
fn refuse_claimed_identity(
    claims: &ClaimTable<String>,
    path: &str,
    label: &str,
    key: &str,
) -> Result<()> {
    if let Some(claimer) = claims.get(&claim_identity(label, key)) {
        return Err(md::vault_error(format!(
            "{path}: link target [[{label}/{key}]] is already claimed by {claimer}, which \
             carries the label with that key value"
        )));
    }
    Ok(())
}

/// One stub row (the shared miss arm): a fresh id, the label's key
/// property mirroring the wikilink's key segment — the one construction
/// both miss paths (own-namespace and named-label) share. The
/// constructor owns both segments' canonical spelling (ADR-0647):
/// compose is idempotent over the already-canonical spellings the
/// primary arm passes, and heals a decomposed wikilink's spelling —
/// the stub's file lands at the canonical name, the same checkpoint
/// rename a decomposed filename takes. The row registers itself in the
/// pass's stub record ([`StubCarriers::carried`]) at the same
/// construction: the spelling, the key property, and the identity the
/// stub carries are recorded once, where they are resolved.
///
/// The stub label's key property: the learned schema's record for that
/// exact spelling, else the default — the default is the
/// schema-unknown label's answer, never a silent fallback over a
/// record the vault walks. The own-namespace arm passes the walked
/// canonical spelling, which always finds the record; the named-label
/// arm's label is by construction not a walked primary (the
/// own-namespace arm owns every walked-primary fold), so no walked
/// record exists for it to skip.
fn stub_row(
    keys: &BTreeMap<String, String>,
    ids: &mut IdAssignment,
    stubs: &mut StubCarriers,
    label: &str,
    key: &str,
) -> ResolvedTarget {
    let label = md::compose(label);
    let key = md::compose(key);
    let target_key = vault_key(&label, &key);
    let key_name = keys
        .get(&label)
        .cloned()
        .unwrap_or_else(|| DEFAULT_KEY_PROPERTY.to_string());
    let id = ids.assign_fresh(&target_key);
    stubs.carried(&label, &key_name, &key, id);
    let mut stub_props = BTreeMap::new();
    stub_props.insert(key_name, Value::String(key.into()));
    ResolvedTarget::Stub {
        key: target_key,
        node: Node {
            id,
            labels: Arc::new(vec![label]),
            properties: relate_core::PropertyMap::share(stub_props),
        },
    }
}

/// Resolve a short-form link target (ADR-0406 §4): the unique
/// case-folded name match over the loaded keys — by construction
/// already a key in the id map. No match, or several, fails
/// closed with the authored errors naming the file.
fn resolve_short_target(ids: &IdAssignment, path: &str, name: &str) -> Result<(String, i64)> {
    // The candidate set is the owned basename index — the same
    // membership, in the id map's own key order, a scan of the map
    // would yield (every insertion maintains both tables), so the
    // unique/ambiguous verdict is the scan's, at one lookup.
    match ids.short_links.candidates(fold_case(name)) {
        Some(group) if group.len() == 1 => {
            let only = group
                .iter()
                .next()
                .expect("a one-element group holds its element");
            Ok((
                only.clone(),
                *ids.ids()
                    .get(only)
                    .expect("the id pass keyed every parsed file"),
            ))
        }
        // A present group is never empty — an entry is created only by
        // the insertion that fills it — so no-candidate is exactly the
        // absent-group case.
        None => Err(md::vault_error(format!(
            "{path}: short-form link [[{name}]] has no candidate; use the \
             full form [[Label/<key>]] or create the note"
        ))),
        Some(group) => {
            // The set already carries the id map's key order by
            // construction — the order a fresh scan would list
            // candidates in — so the ambiguous listing is a plain
            // iteration.
            let listed = group
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            Err(md::vault_error(format!(
                "{path}: short-form link [[{name}]] is ambiguous between {listed}; \
                 use the full form"
            )))
        }
    }
}

/// The short-form link candidate index: every loaded key grouped by
/// its case-folded basename, so a `[[name]]` target resolves at one
/// lookup instead of a fold over every key per link. Owned by
/// [`IdAssignment`]: seeded once from the filled id map and maintained
/// by the same method that inserts keys, so the membership always
/// equals the map's — which is what the unique/ambiguous verdict
/// reads.
#[derive(Default)]
struct ShortLinkIndex {
    by_folded_name: BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl ShortLinkIndex {
    /// The grouping policy's one home: one key joins its case-folded
    /// basename's group.
    fn insert(&mut self, key: &str) {
        self.by_folded_name
            .entry(fold_case(file_name(key)))
            .or_default()
            .insert(key.to_string());
    }

    /// The case-folded basename's candidate keys, in the id map's own
    /// key order (a set of the map's keys) — the same membership and
    /// order a scan of the id map would yield. A present group is
    /// never empty: an entry is created only by the insertion that
    /// fills it, so `None` is exactly the no-candidate case.
    fn candidates(&self, folded_name: String) -> Option<&std::collections::BTreeSet<String>> {
        self.by_folded_name.get(&folded_name)
    }
}

/// Load phase 3 (ADR-0406 §4): relationships from outgoing links, with
/// unresolved full-form targets materialized as stub nodes; stable
/// relationship ids restore from the manifest's identity map.
/// `claims` is the label-key rule's enforced set (the first stage's
/// output, [`super::label_keys::LabelKeyStage`]): a full-form target
/// onto a claimed identity refuses ([`refuse_claimed_identity`])
/// before the ladder could stub a second carrier over it. Returns
/// the rel side's assignment state — the assigned identity map and
/// the allocator's final next-free value — beside the pass's stub
/// record ([`StubCarriers`]), the label-key rule's second stage's
/// input. Stub and relationship rows
/// install in bounded slices (the codec's one `INSTALL_SLICE_ROWS`
/// ceiling: one store lock and one name cache per slice), flushed as
/// the pass resolves — nothing in the pass reads an installed row
/// (the walked nodes install one pass later, after the label-key
/// mirror), and the flush order keeps every stub ahead of the rel
/// rows that reference it. Only the returned identity map holds state
/// proportional to the vault; the stub record beside it is bounded by
/// the stubs the pass materialized.
pub(super) fn resolve_links_and_stubs(
    graph: &dyn relate_engine_api::GraphImport,
    canonical: &super::CanonicalVault,
    claims: &ClaimTable<String>,
    ids: &mut IdAssignment,
    rel_ids: &BTreeMap<String, i64>,
    next_rel_id: i64,
    value_encoding: u64,
) -> Result<(IdAssigner, StubCarriers)> {
    let parsed = &canonical.files;
    let keys = &canonical.keys;
    let labels = WalkedLabelIndex::of(canonical);
    let mut stubs = StubCarriers {
        labels: BTreeMap::new(),
        identities: BTreeMap::new(),
    };
    let mut pending = PendingSlices::new();
    let mut rels = IdAssigner::new(IdKind::Relationship, next_rel_id)?;

    // Relationships from outgoing links; unresolved targets materialize
    // stub nodes (ADR-0406 §4). Set semantics: the crate already
    // deduplicated exact entries within each list.
    for file in parsed {
        for (rel_type, entries) in &file.doc.links {
            for entry in entries {
                // Resolve the target to the resolved vault key and its
                // id; a fresh full-form target queues its stub row
                // right in the arm that produced it.
                let (target_key, end_id) = match &entry.target {
                    md::LinkTarget::Full { label, key } => {
                        // Check-then-resolve: the label-key rule's link
                        // half refuses a target onto a claimed identity
                        // before the ladder could stub a second carrier
                        // over it.
                        refuse_claimed_identity(claims, &file.path, label, key)?;
                        match resolve_full_target(keys, ids, &mut stubs, &labels, label, key) {
                            ResolvedTarget::Existing { key, id } => (key, id),
                            ResolvedTarget::Stub { key, node } => {
                                let id = node.id;
                                pending.push_stub(node);
                                (key, id)
                            }
                        }
                    }
                    md::LinkTarget::Short(name) => resolve_short_target(ids, &file.path, name)?,
                };
                // An empty property map decodes to the empty map (the
                // codec's converter iterates nothing) — no special
                // case, same as the checkpoint side.
                let properties = props_from_cypher_json(&entry.properties, value_encoding)
                    .map_err(|e| {
                        Error::storage(format!(
                            "{path}: relationship {rel_type}: {e}",
                            path = file.path
                        ))
                    })?;
                let identity = rel_identity(&file.key, rel_type, &target_key, &entry.properties);
                // The manifest invariant's rel half rides the one
                // assigner the node side restores through.
                let id = rels.assign(rel_ids.get(&identity).copied(), &identity)?;
                pending.push_rel(Relationship {
                    id,
                    start: *ids
                        .ids()
                        .get(&file.key)
                        .expect("the id pass keyed every parsed file"),
                    end: end_id,
                    rel_type: rel_type.clone(),
                    properties: relate_core::PropertyMap::share(properties),
                });
                pending.flush_when_full(graph, &file.path)?;
            }
        }
    }
    // The tail flush names the last parsed file, mirroring the node
    // batches' tail attribution.
    let tail = parsed
        .last()
        .map(|file| file.path.as_str())
        .unwrap_or_default();
    pending.flush(graph, tail)?;
    Ok((rels, stubs))
}

/// The link pass's pending install rows (load phase 4's buffering
/// protocol, owned): the stub and relationship buffers, the
/// `INSTALL_SLICE_ROWS` ceiling check, and the flush order — every
/// stub ahead of the rel rows that reference it — in one home, so the
/// resolver's loop reads one link entry → one row and the slice
/// policy is never re-spelled at a call site.
struct PendingSlices {
    stubs: Vec<Node>,
    rels: Vec<Relationship>,
}

impl PendingSlices {
    fn new() -> Self {
        Self {
            stubs: Vec::new(),
            rels: Vec::new(),
        }
    }

    /// A fresh full-form target's stub row.
    fn push_stub(&mut self, node: Node) {
        self.stubs.push(node);
    }

    /// One resolved link's relationship row.
    fn push_rel(&mut self, rel: Relationship) {
        self.rels.push(rel);
    }

    /// Flush when the rel buffer reached the ceiling: every stub was
    /// planned in the same entry iteration as a rel that references
    /// it, so a flush point never installs a rel ahead of its stub.
    /// A failing install is a graph-side validation over the slice:
    /// the flush names the entry whose push filled the buffer — the
    /// slice's tail, the same attribution style the node batches
    /// carry — so the offending vault content stays locatable.
    fn flush_when_full(
        &mut self,
        graph: &dyn relate_engine_api::GraphImport,
        through: &str,
    ) -> Result<()> {
        if self.rels.len() < INSTALL_SLICE_ROWS {
            return Ok(());
        }
        self.flush(graph, through)
    }

    /// Drain both buffers: stubs first, then rels.
    fn flush(&mut self, graph: &dyn relate_engine_api::GraphImport, through: &str) -> Result<()> {
        if !self.stubs.is_empty() {
            graph
                .load_checkpoint_nodes(&self.stubs)
                .map_err(|e| Error::storage(format!("{through}: restoring stub nodes: {e}")))?;
            self.stubs.clear();
        }
        if !self.rels.is_empty() {
            graph.load_checkpoint_rels(&self.rels).map_err(|e| {
                Error::storage(format!("{through}: restoring relationship rows: {e}"))
            })?;
            self.rels.clear();
        }
        Ok(())
    }
}
