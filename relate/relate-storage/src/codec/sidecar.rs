//! The sidecar store family's shared machinery (ADR-0406 §3–§5,
//! ADR-0834 §6): a store whose snapshot is a folder of user files, with
//! the WAL and the engine sidecar under the hidden `.relate/`. The
//! markdown vault and a folder codec's store are its two members; this
//! module is codec-neutral and names neither.
//!
//! What every member shares lives here: the layout vocabulary
//! ([`layout`]), the sidecar manifest and its one probe ([`manifest`]),
//! the guarded-file walk and its stat guards ([`vault`], under the
//! walk-admission exclusion set of [`super::exclude`]), the
//! copy-on-write journal
//! ([`journal`]), the guarded census and the journaled apply
//! ([`checkpoint`]), the stable-id assigner ([`ids`]), and the
//! path policy ([`paths`]). A member supplies its [`GuardedClass`] —
//! which files it guards, which it regenerates as views, which entries
//! its walk enumerates, the exclusions it walks under, and the error
//! its refusals speak — and, as a [`SidecarFamily`], the extension
//! record its manifest carries.

use relate_core::{Error, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::exclude::VaultExclusions;
use super::{OpenTail, ReplayWindow};
#[cfg(not(target_arch = "wasm32"))]
use crate::codec::SnapshotCodecKind;
use crate::StoreTarget;

mod checkpoint;
mod ids;
mod journal;
mod layout;
mod manifest;
mod vault;

pub(in crate::codec) use checkpoint::{apply_journaled, guarded_census, ApplyFiles, GuardedFiles};
pub(in crate::codec) use ids::{IdAssigner, IdKind};
pub(in crate::codec) use journal::{pending_journal_paths, recover};
#[cfg(test)]
pub(in crate::codec) use layout::LEGACY_MANIFEST;
pub(crate) use layout::{
    engine_dir, engine_dir_probe_error, legacy_sidecar_error, LegacySidecarRepair, SidecarSpelling,
    ENGINE_DIR, LEGACY_ENGINE_DIR, MANIFEST, WAL_DIR,
};
#[cfg(test)]
pub(in crate::codec) use layout::{JOURNAL_DIR, JOURNAL_INTENT, JOURNAL_PREIMAGE, JOURNAL_STAGED};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use manifest::probe_manifest_at;
#[cfg(test)]
pub(in crate::codec) use manifest::MAX_SIDECAR;
pub(crate) use manifest::{
    has_store_files, manifest_exclude, published_checkpoint_lsn, read_manifest_cold,
    read_manifest_core, sidecar_evidence, FolderIdentity, ManifestProbe, NoExtension, SidecarCodec,
    SidecarManifest, SidecarMember,
};
pub(in crate::codec) use manifest::{probe_sidecar, read_manifest, write_manifest, FileStat};
pub(in crate::codec) use vault::read::read_walked;
#[cfg(test)]
pub(in crate::codec) use vault::read::{take_read_workers, with_read_workers};
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::codec) use vault::visible_sorted_entries;
pub(in crate::codec) use vault::{file_name, vault_stats, VaultFile, VaultWalk, WalkedPath};

/// Which entries a sidecar store's walk enumerates (ADR-0406 §4,
/// ADR-0863) — the class's one walk-scope fact. A hidden directory
/// (`.relate/`, `.git/`) is never walked in either scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::codec) enum WalkScope {
    /// Visible entries only: every hidden entry is skipped unstated (a
    /// markdown vault).
    Visible,
    /// Hidden plain files too (a folder store): a hidden entry is
    /// admitted exactly like a visible one — a symlink or special file
    /// refused, a control-byte name refused when the class admits it —
    /// except that a hidden directory is never descended into.
    WithHiddenFiles,
}

/// A family member's identity and refusal voice (ADR-0834 §6): which
/// member it is and the words its refusals speak — all the sidecar's
/// readers and writer, the journal's records and the journaled apply
/// need of a member; the walk's admission policy is [`GuardedClass`]'s.
pub(in crate::codec) trait SidecarVoice: Sync {
    /// The family member — the codec its sidecar names.
    fn member(&self) -> SidecarMember;
    /// The member's one noun for the store in its refusals ("markdown
    /// vault", "folder").
    fn noun(&self) -> &'static str {
        self.member().noun()
    }
    /// The member's error, carrying `message`.
    fn error(&self, message: String) -> Error;
}

/// The files a sidecar store guards (ADR-0406 §5, ADR-0834 §6) — the
/// one admission the walk, the guards and the journal consult, supplied
/// by the family member (the markdown vault's node files, or the files
/// a folder codec declares), so every member shares every pass below it
/// while the shared layer never names a member.
pub(in crate::codec) trait GuardedClass: SidecarVoice {
    /// Whether a walked, store-relative path belongs to the guarded
    /// class — the one admission: a member that guards the
    /// store-reserved root files (a folder store, ADR-0837 §3) admits
    /// them here, and one that does not never walks them.
    fn admits(&self, path: &str) -> bool;
    /// Whether a walked path is one of the member's generated views —
    /// regenerated wholesale at every checkpoint, never guarded. A
    /// member without views answers `false` everywhere, so its walk
    /// never collects (and its rollback never deletes) a file it did
    /// not guard.
    fn is_view(&self, path: &str) -> bool;
    /// Which entries the member's walk enumerates.
    fn scope(&self) -> WalkScope;
    /// The walk-admission exclusion set the member walks under
    /// (ADR-0804): a markdown vault's resolved `markdown.exclude` — the
    /// set the class was built over — the empty set for a folder store.
    /// A walk under a sidecar's recorded set (the journal's intent, the
    /// byte accounting) names that set at the walk instead
    /// ([`VaultWalk::under`]).
    fn exclusions(&self) -> &VaultExclusions;
}

/// A sidecar family member: its guarded class plus the extension record
/// its manifest carries beside the shared core.
pub(in crate::codec) trait SidecarFamily: GuardedClass {
    type Ext: Serialize + DeserializeOwned + Clone + PartialEq + std::fmt::Debug;
}

/// Whether the store changed on disk since the last checkpoint — the
/// dirty-WAL open guard's predicate (ADR-0406 §5), through the one
/// stat-first `vault_matches` form. `false` when there is no manifest
/// yet. The walk runs under the family's admission set — the open's
/// one set (ADR-0804), the same value the load's walk admitted: an
/// edited exclusion list between the checkpoint and this open shifts
/// the admission, and a guard walking the older set would pass an
/// older expectation over a differently-admitted base — the exact
/// replay this guard exists to refuse. The guard consults only the
/// recorded stats, so it reads the codec-neutral projection of the
/// member's sidecar, never its extension record.
pub(in crate::codec) fn changed_since_checkpoint(
    target: &StoreTarget,
    class: &dyn GuardedClass,
) -> Result<bool> {
    let Some(manifest) = read_manifest::<NoExtension>(target, class)? else {
        return Ok(false);
    };
    Ok(!vault::vault_matches_stat_first(
        &VaultWalk::new(&*target.vfs(), class),
        &manifest,
    )?)
}

/// The sidecar store's writable-open tail (ADR-0406 §5): the dirty-WAL
/// guard first — with WAL records past the checkpoint LSN, replaying
/// deltas over a store that changed underneath is refused instead of
/// corrupting the base — then, the base proven safe, the load's
/// deferred re-baseline publishes, so the edits the load picked up
/// become the guard's new expectation without ever bypassing the
/// refusal. The guard walks under the family's admission set
/// (ADR-0804) — the one value the load's walk admitted.
pub(in crate::codec) fn finish_open(
    target: &StoreTarget,
    class: &dyn GuardedClass,
    tail: OpenTail<'_>,
) -> Result<()> {
    check_open_guard(target, class, &tail.window)?;
    match tail.deferred {
        Some(action) => action.run(target),
        None => Ok(()),
    }
}

fn check_open_guard(
    target: &StoreTarget,
    class: &dyn GuardedClass,
    window: &ReplayWindow,
) -> Result<()> {
    if window.wal_lsn > window.checkpoint_lsn && changed_since_checkpoint(target, class)? {
        return Err(class.error(format!(
            "the {} changed on disk while uncheckpointed writes were pending; reopen without \
             the edits or recover from a checkpointed state",
            class.noun()
        )));
    }
    Ok(())
}

/// The sidecar store's snapshot bytes, summed from metadata alone — the
/// JSON codec's twin sums without reading store bytes, and so does the
/// guarded walk (the paths-only walk never fetches content) — under the
/// exclusion set the sidecar records (ADR-0804): excluded paths are not
/// the store's data. The cold read never refuses a legacy sidecar an
/// info path has no business refusing, and the sidecar it resolved —
/// whichever spelling — counts by the length of the bytes it read. The
/// walked entry carries the walk's own stat, so the sum reads it and
/// never re-stats the path.
pub(in crate::codec) fn snapshot_data_bytes(
    target: &StoreTarget,
    class: &dyn GuardedClass,
) -> Result<u64> {
    let (exclusions, mut sum) = match read_manifest_cold(target)? {
        Some(sidecar) => (VaultExclusions::of(&sidecar.manifest.exclude), sidecar.len),
        None => (VaultExclusions::none(), 0),
    };
    for walked in VaultWalk::under(&*target.vfs(), class, &exclusions).paths()? {
        sum = sum.saturating_add(walked.meta.len);
    }
    Ok(sum)
}

/// Whether a caller-supplied VFS target (already known to hold no
/// published sidecar manifest and no WAL at the default VFS prefix) may
/// attach a virtual empty in-memory WAL for read-only loading
/// (ADR-0807): allowed iff neither engine directory (`.relate/wal` nor
/// `.cypherlite/wal`) holds WAL segments.
pub(crate) fn admits_virtual_readonly_wal(target: &StoreTarget) -> Result<bool> {
    let vfs = target.vfs();
    for spelling in SidecarSpelling::ALL {
        if crate::wal::has_segments(&*vfs, spelling.wal_dir())? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Refuse the store reset on a sidecar store (ADR-0406 §6): its files
/// are hand-authored content — deleting them is the user's call, by
/// hand. The refusal names the store by the noun of the member its
/// sidecar evidences at either spelling (a store not yet adopted is
/// still a sidecar store); the reset entry stays codec-neutral.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn refuse_reset(dir: &std::path::Path) -> Result<()> {
    let Some(member) = manifest::sidecar_member_at_either(dir) else {
        return Ok(());
    };
    let noun = member.noun();
    Err(Error::storage(format!(
        "refusing to reset a {noun} store; delete its {ENGINE_DIR}/ directory (or the legacy \
         {LEGACY_ENGINE_DIR}/ one) and its files by hand"
    )))
}

/// The sidecar family's one pre-lease entry point (ADR-0406 §3,
/// ADR-0623, ADR-0834 §2): it decides "is this open a sidecar store,
/// and whose" once, here at the composition site — an explicit request
/// for a sidecar-family codec, or an engine-written sidecar at
/// **either** spelling, so no pre-lease check depends on the
/// store-layer adoption having happened (the adoption runs last,
/// immediately before the lease) — and the steps below work from that
/// one fact, never re-deriving. The explicit-request guard fires only
/// for a request over a directory carrying a classic codec's
/// root-level store evidence (`graph.json`, a Parquet object family):
/// routing the default WAL into `.relate/` and leasing it would write
/// engine state into another codec's store before `resolve_codec`
/// could refuse the mismatched request. The fact then becomes the
/// pre-lease WAL hint — the sidecar codec, or `None`, no evidence (the
/// classic codecs share one `wal/` layout; a folder of files alone is
/// not a store until it is opened as one).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prepare_lease(
    path: &std::path::Path,
    requested: Option<SnapshotCodecKind>,
) -> Result<Option<SnapshotCodecKind>> {
    let requested_sidecar = requested.filter(|codec| codec.is_sidecar_family());
    if let Some(codec) = requested_sidecar {
        if crate::codec::has_classic_store_evidence_at(path) {
            return Err(Error::storage(format!(
                "mixed snapshot codecs: the directory carries snapshot-file evidence; an \
                 explicit {codec} open would create WAL engine state inside it"
            )));
        }
    }
    Ok(requested_sidecar
        .or_else(|| manifest::sidecar_member_at_either(path).map(SidecarMember::kind)))
}
