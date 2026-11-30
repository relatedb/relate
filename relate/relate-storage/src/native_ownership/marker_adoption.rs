//! ADR-0738's marker adoption — the one home for renaming a directory's
//! legacy ownership markers (`.cypherlite.lock` / `.cypherlite.writer`,
//! `CYPHERLITE-LOCK-v1` role bytes) to the adopted spelling
//! (`.relate.lock` / `.relate.writer`, `RELATE-LOCK-v1`), per family, at
//! a writable open or a reset. The shape follows ADR-0623's
//! engine-directory adoption: every refusing check speaks before any
//! rename, the guard is the writer lease, the rename is the host's
//! no-replace primitive, and a crash inside the window leaves a shape
//! the next writable open resumes. What differs from the
//! engine-directory adoption stays here: the two marker families
//! ([`LOCK_FAMILY`](super::LOCK_FAMILY) and
//! [`WRITER_FAMILY`](super::WRITER_FAMILY)), the per-family
//! classification, the role retype, and the read-only leg's refusal.

use std::io::Read;
use std::path::Path;

use relate_core::{Error, Result};

use super::adopt_rename;
use super::identity::{
    lstat_meta, wrong_role, LEGACY_ROOT_ROLE, LEGACY_WAL_ROLE, ROOT_ROLE, WAL_ROLE,
};
use super::{
    MarkerFamily, LEGACY_LOCK_MARKER, LEGACY_WRITER_LEASE, LOCK_FAMILY, LOCK_MARKER, WRITER_FAMILY,
    WRITER_LEASE,
};
use crate::vfs::native::lease::PreflightLease;
use crate::vfs::native::{native_entry_kind, NativeEntryKind};
use crate::vfs::NativeVfs;

/// One marker entry's shape (ADR-0738) — the file twin of the
/// engine-directory adoption's `EngineEntry`: the entry is absent, a
/// plain regular file (the shape the adoption renames), or anything
/// else (a directory, a symlink).
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerEntry {
    Absent,
    File,
    Other,
}

/// ADR-0738's per-family adoption classification — the marker twin of
/// the engine-directory adoption's `EngineEntry::adoption` (ADR-0623):
/// the one verdict both marker families consult, so the family
/// adoptions, the guard, and the read-only leg can never disagree
/// about what the shapes mean — and every refusal names the file its
/// family actually carries. `AdoptedPresent` is the shape only the
/// lock family can still owe work on: its adopted name may carry
/// legacy role bytes (the torn-window resume); the writer lease carries
/// no bytes, so for that family the shape is finished.
enum MarkerVerdict {
    /// No legacy entry: a fresh or already-adopted family, nothing to do.
    Nothing,
    /// The adopted name is present and the legacy one is not.
    AdoptedPresent,
    /// The legacy entry is a regular file and the adopted name is free:
    /// the rename proceeds.
    Proceed,
    /// A shape the adoption refuses, with the shared case.
    Refuse(MarkerRefusalCase),
}

/// ADR-0738's refusal cases, each carrying what renders it: the
/// offending marker name for a present non-regular entry, nothing for
/// the both-spellings hand repair (that text spells all four names
/// itself).
enum MarkerRefusalCase {
    /// `name` exists and is not a regular file.
    NotRegular(&'static str),
    /// Both spellings of one marker family are present in the directory.
    BothSpellings,
}

/// One family's two entries, probed once with the family it belongs to
/// — the single read of the shapes the owed-check, the refusal check,
/// the guard derivation, and both family adoptions consume, so none of
/// them can disagree with another about what the directory carries or
/// which file a refusal names.
#[derive(Clone, Copy)]
struct MarkerPair {
    family: MarkerFamily,
    legacy: MarkerEntry,
    adopted: MarkerEntry,
}

impl MarkerPair {
    /// The one classification over this pair — the single entry point
    /// every consumer consults. Every cell is spelled, never a
    /// wildcard: a present non-regular legacy entry refuses identically
    /// beside every adopted shape, and spelling the three cells keeps
    /// that visible.
    fn adoption(self) -> MarkerVerdict {
        match (self.legacy, self.adopted) {
            (MarkerEntry::Absent, MarkerEntry::Absent) => MarkerVerdict::Nothing,
            (MarkerEntry::Absent, MarkerEntry::File) => MarkerVerdict::AdoptedPresent,
            (MarkerEntry::Absent, MarkerEntry::Other) => {
                MarkerVerdict::Refuse(MarkerRefusalCase::NotRegular(self.family.adopted))
            }
            (MarkerEntry::Other, MarkerEntry::Absent)
            | (MarkerEntry::Other, MarkerEntry::File)
            | (MarkerEntry::Other, MarkerEntry::Other) => {
                MarkerVerdict::Refuse(MarkerRefusalCase::NotRegular(self.family.legacy))
            }
            (MarkerEntry::File, MarkerEntry::Other) => {
                MarkerVerdict::Refuse(MarkerRefusalCase::NotRegular(self.family.adopted))
            }
            (MarkerEntry::File, MarkerEntry::File) => {
                MarkerVerdict::Refuse(MarkerRefusalCase::BothSpellings)
            }
            (MarkerEntry::File, MarkerEntry::Absent) => MarkerVerdict::Proceed,
        }
    }
}

/// ADR-0738's marker-adoption refusals, one wording per case: the hand
/// repair when both spellings or a non-regular entry is present, and
/// the adopt-at-writable-open refusal the read-only leg raises.
fn marker_refusal(dir: &Path, case: MarkerRefusalCase) -> Error {
    let text = match case {
        MarkerRefusalCase::NotRegular(name) => format!(
            "refusing to open: `{}/{name}` exists and is not a regular file; \
             remove it by hand and retry",
            dir.display()
        ),
        MarkerRefusalCase::BothSpellings => format!(
            "refusing to open: {} carries both the legacy \
             `{LEGACY_LOCK_MARKER}`/`{LEGACY_WRITER_LEASE}` markers and the \
             `{LOCK_MARKER}`/`{WRITER_LEASE}` spelling; delete the stale \
             legacy marker files by hand and retry",
            dir.display()
        ),
    };
    Error::storage(text)
}

/// The read-only leg's adopt-at-writable-open refusal (ADR-0738):
/// read-only never adopts, so a store the adoption still owes work to
/// refuses closed naming the one writable open that adopts it.
fn unadopted_store_refusal(dir: &Path) -> Error {
    Error::storage(format!(
        "the store still carries the legacy \
         `{LEGACY_LOCK_MARKER}`/`{LEGACY_WRITER_LEASE}` markers at {}; \
         open it writable once to adopt the \
         `{LOCK_MARKER}`/`{WRITER_LEASE}` spelling",
        dir.display()
    ))
}

/// The marker-adoption rename failure (ADR-0738): the store keeps its
/// legacy spelling — a crash inside the window re-adopts at the next
/// writable open, and the no-replace primitive refuses a raced-in
/// adopted name instead of moving over it.
fn marker_rename_error(err: impl std::fmt::Display) -> Error {
    Error::storage(format!("adopting the legacy ownership marker: {err}"))
}

fn marker_entry(dir: &Path, name: &str) -> Result<MarkerEntry> {
    match lstat_meta(&dir.join(name))? {
        None => Ok(MarkerEntry::Absent),
        Some(meta) => Ok(match native_entry_kind(&meta) {
            NativeEntryKind::File => MarkerEntry::File,
            _ => MarkerEntry::Other,
        }),
    }
}

fn marker_pair(dir: &Path, family: MarkerFamily) -> Result<MarkerPair> {
    Ok(MarkerPair {
        family,
        legacy: marker_entry(dir, family.legacy)?,
        adopted: marker_entry(dir, family.adopted)?,
    })
}

/// The legacy role bytes under the adopted name (ADR-0738) — the
/// non-refusing core of the torn-window probe and the retype: legacy
/// root and wal roles map onto their adopted spellings; anything else —
/// empty, already-adopted, foreign — is `None`, never an error. What
/// each caller does with a `None` is its own policy: the retype skips
/// it, the pre-rename read refuses it through [`retyped_role`].
fn legacy_role(bytes: &[u8]) -> Option<&'static [u8]> {
    if bytes == LEGACY_ROOT_ROLE {
        return Some(ROOT_ROLE);
    }
    if bytes == LEGACY_WAL_ROLE {
        return Some(WAL_ROLE);
    }
    None
}

/// The role a legacy-typed marker retypes to (ADR-0738), for the arm
/// that is about to rename: empty stays empty (the open path's existing
/// role-write rules apply once the store is adopted), and foreign bytes
/// refuse through the one foreign-marker refusal, naming the path that
/// carries them — before any mutation.
fn retyped_role(legacy_bytes: &[u8], marker: &Path) -> Result<Option<&'static [u8]>> {
    if legacy_bytes.is_empty() {
        return Ok(None);
    }
    match legacy_role(legacy_bytes) {
        Some(role) => Ok(Some(role)),
        None => Err(wrong_role(marker)),
    }
}

/// The torn window's resume shape (ADR-0738): a crash between the
/// rename and the retype leaves the adopted lock carrying legacy role
/// bytes with nothing at the legacy spelling. The read is deliberately
/// lock-free — the owed-check must never contend with a live opener's
/// or refuser's lock on a file it is only peeking at — through the
/// crate's one lock-free regular-file opener (a final-component symlink
/// never opens), and capped at the admission reader's 128-byte window,
/// so a corrupt marker cannot make every writable open read it whole; a
/// file whose first window carries a legacy role plus a tail is
/// foreign, not torn. The probed entry decides whether there is
/// anything to read; a marker that vanishes between the probe and the
/// read is not torn (the lease below speaks for the shape it then
/// finds).
fn adopted_lock_torn(dir: &Path, lock: &MarkerPair) -> Result<bool> {
    if lock.adopted != MarkerEntry::File {
        return Ok(false);
    }
    // The shape probe said a regular file is there. A marker that
    // vanishes before the read is not torn — the typed absence idiom
    // decides that, and the open below then fails closed through its
    // own error only when something is genuinely mutating the store.
    if lstat_meta(&dir.join(LOCK_FAMILY.adopted))?.is_none() {
        return Ok(false);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    relate_core::file_identity::nofollow(&mut opts);
    let file = NativeVfs::open_checked_existing(&dir.join(lock.family.adopted), &opts)?;
    let mut window = Vec::new();
    match file
        .take(crate::vfs::native::lease::MARKER_READ_WINDOW)
        .read_to_end(&mut window)
    {
        Ok(_) => Ok(legacy_role(&window).is_some()),
        // A marker exclusively held by a live refuser or opener (a
        // reset's lease, a lock_directory taker) cannot be peeked at on
        // Windows — byte-range locks block cross-handle reads. The
        // probe answers "cannot tell" and never acts on it: the lease
        // below hits the same lock and surfaces the contention as the
        // typed `Locked` it is. Unix flock is per-handle and never
        // blocks the read, so the arm is Windows-only.
        Err(err) if is_windows_lock_violation(&err) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// The Windows "another handle holds this file or region" errno pair —
/// `ERROR_SHARING_VIOLATION` (32) and `ERROR_LOCK_VIOLATION` (33),
/// matched as values because std's decode leaves them `Uncategorized`
/// on this toolchain (the same direct-errno discipline
/// `exclusive_rename_unsupported` applies).
fn is_windows_lock_violation(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

/// Whether the probed pairs leave adoption work owed (ADR-0738): any
/// legacy entry in either family, or the torn lock's legacy bytes under
/// the adopted name. Fresh and already-adopted directories answer
/// `false` here — the one fact every entry point relies on to skip the
/// guard entirely.
fn pairs_owed(dir: &Path, lock: &MarkerPair, writer: &MarkerPair) -> Result<bool> {
    Ok(lock.legacy != MarkerEntry::Absent
        || writer.legacy != MarkerEntry::Absent
        || adopted_lock_torn(dir, lock)?)
}

/// Both families' probed pairs, by name (ADR-0738) — the lock family's
/// pair is the torn probe's subject, and no consumer reaches for a
/// family by array position.
struct ProbedFamilies {
    lock: MarkerPair,
    writer: MarkerPair,
}

/// Every refusal speaks before any rename (ADR-0738's
/// fail-before-mutation): a family that will refuse — both spellings,
/// or a non-regular entry — does so before the other family's rename
/// touches the directory.
fn refuse_shapes(dir: &Path, probed: &ProbedFamilies) -> Result<()> {
    for pair in [probed.lock, probed.writer] {
        if let MarkerVerdict::Refuse(case) = pair.adoption() {
            return Err(marker_refusal(dir, case));
        }
    }
    Ok(())
}

/// The adoption's guard (ADR-0738), derived from the same writer-pair
/// classification the writer adoption consumes — the two can never
/// disagree about the shapes. A legacy writer to rename is guarded by
/// the legacy lease (a live pre-rename writer, including an old binary,
/// fails the open with `Error::Locked` instead of being renamed under);
/// the torn shape's retype is guarded by the adopted lease (no legacy
/// file remains, but the retype must still exclude a concurrent
/// writable opener). Every other writer shape — nothing owed, or a
/// refusal [`refuse_shapes`] raised before this point — needs no guard.
/// The lease is opened existing-only, nonblocking (creating the legacy
/// spelling is what the adoption exists to remove); a file that
/// vanishes between the probe and the open fails closed through the
/// open's own error. The guard covers markers present when it is taken:
/// a legacy file created after the probe by a concurrent pre-rename
/// binary is the documented-unsupported mixed-generation race
/// (ADR-0738), caught by the both-spellings refusal at the next open.
/// The temporary lock is the lease module's own unlock-on-drop guard,
/// not a second copy of it.
fn writer_guard(dir: &Path, writer: MarkerVerdict) -> Result<Option<PreflightLease>> {
    let lease = match writer {
        MarkerVerdict::Proceed => WRITER_FAMILY.legacy,
        MarkerVerdict::AdoptedPresent => WRITER_FAMILY.adopted,
        _ => return Ok(None),
    };
    Ok(Some(NativeVfs::lock_existing_writer_lease(dir, lease)?))
}

/// Read a marker file's bytes under a shared lock at an explicit path —
/// the adoption's one spelling-aware read (admission's
/// `lock_and_read_marker` reads the adopted spelling only).
fn read_marker_at(path: &Path) -> Result<Vec<u8>> {
    let file = NativeVfs::lock_existing_regular_file(path)?;
    NativeVfs::read_locked_marker(&file, path)
}

/// Retype a marker's role bytes in place under a shared lock (ADR-0738)
/// — the lease layer's retype primitive, which truncates the longer
/// legacy byte string *inside* the Windows lock transition (a
/// shared-locked handle rejects `SetEndOfFile` there just as it rejects
/// `WriteFile`; the lease module's doc carries the full rationale). A
/// crash between the truncate and the write leaves an empty marker —
/// the admissible pre-ADR-0097 shape, healed by reset, the recorded
/// migration barrier for untyped markers.
fn write_marker_role(path: &Path, bytes: &[u8]) -> Result<()> {
    let file = NativeVfs::lock_existing_regular_file(path)?;
    NativeVfs::retype_under_shared_lock(&file, path, bytes)
}

/// Adopt one directory's lock-marker family (ADR-0738) — the one shared
/// classification, then this family's own post-verdict work: the retype
/// (a legacy-typed role before the rename, and the torn shape's legacy
/// bytes under the adopted name) is the lock family's alone, because
/// only the lock marker carries role bytes. A rename preserves the
/// inode — a rename, never a replace.
fn adopt_lock_marker(dir: &Path, pair: MarkerPair) -> Result<()> {
    match pair.adoption() {
        MarkerVerdict::Nothing => Ok(()),
        // The torn-window resume: retype only when the adopted name
        // still carries LEGACY role bytes. Already-adopted, empty, or
        // foreign bytes are not this arm's to touch — the family may be
        // fully finished while another still owes work, and foreign
        // bytes are admission's refusal.
        MarkerVerdict::AdoptedPresent => {
            let marker = dir.join(pair.family.adopted);
            if let Some(role) = legacy_role(&read_marker_at(&marker)?) {
                write_marker_role(&marker, role)?;
            }
            Ok(())
        }
        MarkerVerdict::Proceed => {
            // The role is read before the rename: foreign bytes refuse
            // before any mutation, and the read role picks the retype.
            let legacy_marker = dir.join(pair.family.legacy);
            let role = retyped_role(&read_marker_at(&legacy_marker)?, &legacy_marker)?;
            adopt_rename(&legacy_marker, &dir.join(pair.family.adopted))
                .map_err(marker_rename_error)?;
            if let Some(bytes) = role {
                write_marker_role(&dir.join(pair.family.adopted), bytes)?;
            }
            Ok(())
        }
        MarkerVerdict::Refuse(case) => Err(marker_refusal(dir, case)),
    }
}

/// Adopt one directory's writer-lease family (ADR-0738) — the one
/// shared classification, no post-verdict work: the lease file carries
/// no bytes, so an adopted spelling is finished work and adoption is
/// the rename alone.
fn adopt_writer_marker(dir: &Path, pair: MarkerPair) -> Result<()> {
    match pair.adoption() {
        MarkerVerdict::Nothing | MarkerVerdict::AdoptedPresent => Ok(()),
        MarkerVerdict::Proceed => adopt_rename(
            &dir.join(pair.family.legacy),
            &dir.join(pair.family.adopted),
        )
        .map_err(marker_rename_error),
        MarkerVerdict::Refuse(case) => Err(marker_refusal(dir, case)),
    }
}

/// ADR-0738's writable leg: adopt one directory's legacy ownership
/// markers in place. The open path calls it for the root (through
/// [`super::adopt_legacy_layout`], sequenced with the engine-directory
/// adoption) and, after the WAL path is resolved, for the WAL directory
/// (the engine-directory rename may have just moved the tree the WAL
/// markers live in); the reset and offline-adoption entry points call
/// it for their identities before they create any marker. Call it
/// unconditionally: fresh and already-adopted directories no-op here
/// before any lease is touched.
pub(crate) fn adopt_legacy_markers(dir: &Path) -> Result<()> {
    let Some(before) = adoption_owed(dir)? else {
        return Ok(());
    };
    let _guard = writer_guard(dir, before.writer.adoption())?;
    // The policy again, under the guard (see `adoption_owed`).
    let Some(probed) = adoption_owed(dir)? else {
        return Ok(());
    };
    adopt_lock_marker(dir, probed.lock)?;
    adopt_writer_marker(dir, probed.writer)?;
    Ok(())
}

/// Probe both families' pairs — refusal and owed-ness decide nothing
/// here (the policy entry below and the read-only leg decide).
fn classify_families(dir: &Path) -> Result<ProbedFamilies> {
    Ok(ProbedFamilies {
        lock: marker_pair(dir, LOCK_FAMILY)?,
        writer: marker_pair(dir, WRITER_FAMILY)?,
    })
}

/// The writable leg's one policy entry (ADR-0738): probe both families,
/// refuse any refused shape, and answer the probed pairs only when
/// adoption work is still owed. Runs before the guard and again under
/// it — a racing adoption between the two may finish the work, and a
/// finished store is never renamed.
fn adoption_owed(dir: &Path) -> Result<Option<ProbedFamilies>> {
    let probed = classify_families(dir)?;
    refuse_shapes(dir, &probed)?;
    if pairs_owed(dir, &probed.lock, &probed.writer)? {
        Ok(Some(probed))
    } else {
        Ok(None)
    }
}

/// ADR-0738's read-only leg: read-only never adopts, so a store the
/// adoption still owes work to refuses closed — through the same
/// per-family classification the writable adoption consults, so the
/// message always names the repair the writable open would actually
/// run: a family carrying both spellings names the hand repair, a
/// non-regular entry names the same removal the writable adoption
/// demands, a legacy entry or the torn lock names the one writable
/// open that adopts or finishes it. A directory with no markers at all
/// keeps the open path's own "requires an existing database" refusal.
/// An alias spelling of the root probes twice, harmlessly: both probes
/// are read-only.
pub(crate) fn refuse_unadopted_legacy_markers(root: &Path, wal: &Path) -> Result<()> {
    let second = (wal != root).then_some(wal);
    for dir in [Some(root), second].into_iter().flatten() {
        // The writable leg's one policy entry, consumed not re-derived:
        // its refusals speak first (one refusal precedence for both
        // legs), and any still-owed work names the one writable open
        // that adopts or finishes it.
        if adoption_owed(dir)?.is_some() {
            return Err(unadopted_store_refusal(dir));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
