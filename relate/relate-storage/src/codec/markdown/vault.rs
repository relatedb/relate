//! The vault filesystem walk (ADR-0406 §4): the walked models and the
//! guard stats — plus the shared `vault_matches` predicate and its
//! stat-first form. The traversal half (the `VaultWalk` context and
//! its machinery) lives in `walk`; the byte-fetching half — the
//! serial and striped read pass — lives in [`read`].
//!
//! Every entry point takes the store's resolved exclusion set
//! ([`exclude::VaultExclusions`], ADR-0804): an excluded path — file
//! or directory — is not vault content to the engine, skipped before
//! the walk stats it, exactly like a hidden entry, and a directory
//! excluded here is never descended into.
//!
//! Extracted from `mod.rs` (the no-1k-line rule, LABS-311).

use std::collections::BTreeMap;

use relate_markdown as md;

use super::manifest::{FileStat, VaultManifest};
use crate::vfs::{read_to_vec, VfsMeta};
use relate_core::Result;

mod walk;

#[cfg(not(target_arch = "wasm32"))]
pub(super) use walk::has_node_file;
pub(super) use walk::{engine_entries, VaultWalk};

/// The vault I/O worker ceiling — the one policy the concurrent walk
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

/// One walked `.md` entry: its path and the stat the walk's own
/// metadata fetch captured — the bytes-free shape the walk context's
/// [`vault`](VaultWalk::vault) read passes over. Clone: the read pass
/// carries each walked entry into its [`VaultFile`] by clone, so the
/// model's field list lives in this one home.
#[derive(Clone)]
pub(super) struct WalkedPath {
    pub(super) path: String,
    /// The entry's stat as the walk saw it — length, mtime, shape —
    /// carried so the guard's stat-first comparison (ADR-0406 §5)
    /// consults the walk's own fetch instead of a second stat pass.
    pub(super) meta: VfsMeta,
}

impl WalkedPath {
    /// The file's name stem: the on-disk path minus `.md` (nested key
    /// paths keep their `/` separators) — the *filename* fact, distinct
    /// from the `Label/name` vault key load derives from it.
    pub(super) fn stem(&self) -> &str {
        self.path
            .strip_suffix(".md")
            .expect("walked vault paths end in .md")
    }

    /// A root file — loaded under the implicit `:Vault` label
    /// (ADR-0406 §2): precisely a vault-relative path holding no `/`.
    /// The fact is asked of the path, never a flag stored beside it.
    pub(super) fn root_file(&self) -> bool {
        !self.path.contains('/')
    }
}

/// One `.md` file in the vault: the walked entry (path, stat, root
/// classification — the walked model's one field list) plus its bytes.
pub(super) struct VaultFile {
    pub(super) walked: WalkedPath,
    pub(super) bytes: Vec<u8>,
}

/// The reserved-view name class, over the vault walk's own
/// `file_name` extractor — the one spelling of the predicate, consulted
/// by the node-file filter, the view walk, and the checkpoint's
/// deletion-phase pruning.
pub(super) fn path_is_view(path: &str) -> bool {
    md::is_reserved_view_file_name(file_name(path))
}

/// The walk's one file-admission rule — the predicate both platform
/// traversals consult at their push site: a reserved generated-view
/// filename (judged through the case fold, so `Index.md` is the view
/// the same way `index.md` is) or any non-`.md` entry is not a node
/// file. One spelling, cfg-independent, the way the walk's entry
/// enumeration owns the hidden/symlink/sorted rules.
fn is_node_file(entry: &str) -> bool {
    !path_is_view(entry) && entry.ends_with(".md")
}

/// The walk's byte-fetching half — the serial and striped read pass
/// (ADR-0406 §4). Visible within the codec subtree for the test
/// seams; the pass itself is the walk's own.
pub(in crate::codec::markdown) mod read;

/// The path's final segment — the whole path at the vault root.
pub(super) fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

pub(super) fn crc(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// ADR-0406 §5's one predicate — the vault's guarded files match the
/// manifest's expectation — consulted by the checkpoint external-write
/// guard and journal recovery, so both roles provably share one
/// definition. Every consumer lives inside the `codec::markdown`
/// subtree, so the grade is `pub(super)`, matching the sibling walk and
/// stat helpers.
pub(super) fn vault_matches(stats: &BTreeMap<String, FileStat>, manifest: &VaultManifest) -> bool {
    stats == &manifest.files
}

/// The stat-first form of the guard predicate (ADR-0406 §5), beside
/// its sibling [`vault_matches`] — the guard's one home: a file whose
/// recorded length and mtime both match is unchanged without reading a
/// byte; only when the VFS reports no mtime (or the recorded one is
/// absent) does the comparison fall back to the crc. The walk runs
/// under `walk`'s exclusion set — the one the caller resolved for the
/// comparison it is making — so an excluded file's edits are invisible
/// to the guard: not vault content, not drift.
pub(super) fn vault_matches_stat_first(
    walk: &VaultWalk<'_>,
    manifest: &VaultManifest,
) -> Result<bool> {
    // The file SET must match first: a file added to the vault shifts
    // every path-order node id, so replaying id-based redo over it is
    // the exact corruption ADR-0406 §5 refuses — the paths-only walk
    // detects it without reading a byte. The walk's result is
    // path-sorted and the manifest's files map is a BTreeMap, so the
    // set check is one comparison of the two ordered sequences — no
    // collected map, no per-file re-proof.
    let walked = walk.paths()?;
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

/// Reserved views are excluded (regenerated wholesale, never guarded).
pub(super) fn vault_stats(files: &[VaultFile]) -> BTreeMap<String, FileStat> {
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
