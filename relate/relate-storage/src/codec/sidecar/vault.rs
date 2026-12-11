//! The guarded-file walk (ADR-0406 §4, ADR-0834 §6): the walked models
//! and the guard stats — plus the shared `vault_matches` predicate and
//! its stat-first form. The traversal half (the `VaultWalk` context and
//! its machinery) lives in `walk`; the byte-fetching half — the serial
//! and striped read pass — lives in [`read`].
//!
//! Every walk runs under its class's exclusion set
//! ([`crate::codec::exclude::VaultExclusions`], ADR-0804): an excluded path —
//! file or directory — is not store content to the engine, skipped
//! before the walk stats it, exactly like a hidden entry, and a
//! directory excluded here is never descended into. Which files the
//! walk guards — and which it enumerates at all — is the store's
//! [`FolderFiles`](crate::codec::folder::FolderFiles).

use std::collections::BTreeMap;

use super::manifest::{FileStat, SidecarManifest};
use crate::codec::folder::FolderFiles;
use crate::vfs::{read_to_vec, VfsMeta};
use relate_core::Result;

mod walk;

#[cfg(not(target_arch = "wasm32"))]
pub(in crate::codec) use walk::visible_sorted_entries;
pub(in crate::codec) use walk::{engine_entries, VaultWalk};

/// The walk's I/O worker ceiling — the one policy the concurrent walk
/// and the striped read (`read`) both consult, so it lives here, the
/// lowest module the two sibling consumers share. Both passes are
/// syscall-bound (one stat or open/read chain per entry or file), so
/// the kernel, not the core count, is the wall: warm, eight
/// concurrent workers measured no better than four and sixteen
/// measurably worse; cold, what matters is queue depth against
/// per-file disk latency, and eight keeps the warm passes at their
/// floor while the cold ones get the depth.
#[cfg(not(target_arch = "wasm32"))]
const IO_WORKER_CAP: usize = 8;

/// One walked guarded entry: its path and the stat the walk's own
/// metadata fetch captured — the bytes-free shape the walk context's
/// [`vault`](VaultWalk::vault) read passes over. Clone: the read pass
/// carries each walked entry into its [`VaultFile`] by clone, so the
/// model's field list lives in this one home.
#[derive(Clone)]
pub(in crate::codec) struct WalkedPath {
    pub(in crate::codec) path: String,
    /// The entry's stat as the walk saw it — length, mtime, shape —
    /// carried so the guard's stat-first comparison (ADR-0406 §5)
    /// consults the walk's own fetch instead of a second stat pass.
    pub(in crate::codec) meta: VfsMeta,
}

/// One guarded file: the walked entry (path and stat — the walked
/// model's one field list) plus its bytes.
pub(in crate::codec) struct VaultFile {
    pub(in crate::codec) walked: WalkedPath,
    pub(in crate::codec) bytes: Vec<u8>,
}

/// The walk's byte-fetching half — the serial and striped read pass
/// (ADR-0406 §4); the family re-exports the pass and its test seams.
pub(super) mod read;

/// The path's final segment — the whole path at the store root.
pub(in crate::codec) fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Whether `manifest` guards the walked `path` — the one reading of
/// the sidecar's guard scope both guard predicates consult: every
/// walked file, or, for a sidecar that does not guard the store's own
/// files (a markdown sidecar an older engine wrote, ADR-0877), the
/// codec's files alone.
fn guarded_by(manifest: &SidecarManifest, class: &FolderFiles<'_>, path: &str) -> bool {
    manifest.guards_store_files || !class.is_store_file(path)
}

/// ADR-0406 §5's one predicate — the store's guarded files match the
/// manifest's expectation — consulted by the checkpoint external-write
/// guard and journal recovery, so both roles provably share one
/// definition, compared over the files the manifest guards
/// ([`guarded_by`]).
pub(in crate::codec) fn stats_match(
    stats: &BTreeMap<String, FileStat>,
    manifest: &SidecarManifest,
    class: &FolderFiles<'_>,
) -> bool {
    stats
        .iter()
        .filter(|(path, _)| guarded_by(manifest, class, path))
        .eq(manifest.files.iter())
}

/// The stat-first form of the guard predicate (ADR-0406 §5), beside
/// its sibling [`stats_match`] — the guard's one home: a file whose
/// recorded length and mtime both match is unchanged without reading a
/// byte; only when the VFS reports no mtime (or the recorded one is
/// absent) does the comparison fall back to the crc. The walk runs
/// under `walk`'s exclusion set — the one the caller resolved for the
/// comparison it is making — so an excluded file's edits are invisible
/// to the guard: not store content, not drift.
pub(super) fn vault_matches_stat_first(
    walk: &VaultWalk<'_>,
    manifest: &SidecarManifest,
) -> Result<bool> {
    // The file SET must match first: a file added to the store shifts
    // every path-order node id, so replaying id-based redo over it is
    // the exact corruption ADR-0406 §5 refuses — the paths-only walk
    // detects it without reading a byte. The walk's result is
    // path-sorted and the manifest's files map is a BTreeMap, so the
    // set check is one comparison of the two ordered sequences — no
    // collected map, no per-file re-proof.
    let walked: Vec<WalkedPath> = walk
        .paths()?
        .into_iter()
        .filter(|walked| guarded_by(manifest, walk.class(), &walked.path))
        .collect();
    let same_set = walked
        .iter()
        .map(|walked| walked.path.as_str())
        .eq(manifest.files.keys().map(String::as_str));
    if !same_set {
        return Ok(false);
    }
    // The ordered equality above pairs every walked entry with its
    // manifest stat — zip, never a lookup that could miss.
    for (walked, (path, stat)) in walked.iter().zip(&manifest.files) {
        if walked.meta.len != stat.len {
            return Ok(false);
        }
        // The mtime is advisory, never a verdict: a mismatch — a fresh
        // write of identical bytes — falls through to the crc, the one
        // content-based definition of "changed" (FileStat::eq), shared
        // with the backends that report no mtime at all.
        if let (Some(recorded), Some(current)) = (stat.mtime, walked.meta.mtime) {
            if recorded == current {
                continue;
            }
        }
        // No mtime to consult — or a mismatch to prove: the crc.
        let bytes = read_to_vec(walk.vfs(), path)?;
        if stat.differs_from(&bytes) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The guard stats of the walked files (a codec's views are never
/// walked into this half: regenerated wholesale, never guarded).
pub(in crate::codec) fn vault_stats(files: &[VaultFile]) -> BTreeMap<String, FileStat> {
    files
        .iter()
        .map(|file| {
            (
                file.walked.path.clone(),
                FileStat {
                    mtime: file.walked.meta.mtime,
                    ..FileStat::of(&file.bytes)
                },
            )
        })
        .collect()
}
