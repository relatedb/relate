//! The vault filesystem traversal (ADR-0406 §4, ADR-0804): the one
//! `VaultWalk` context — its entry, the entry enumeration with the
//! dir/file split it owns, and the serial tails (the wasm32
//! recursion, the post-order prune). The native concurrent traversal
//! and its queue kit live in `queue`; the byte-fetching half in
//! `read`. Extracted from `vault.rs`, the no-1k-line rule (LABS-311).

use relate_markdown as md;

#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;

use super::super::exclude::VaultExclusions;
use super::{file_name, is_node_file, path_is_view, read, VaultFile, WalkedPath};
use crate::vfs::{virt_join, Vfs, VfsEntryKind, VfsMeta};
use relate_core::Result;

#[cfg(not(target_arch = "wasm32"))]
mod queue;

/// The walk's one context (ADR-0804): the vault's VFS beside the
/// store's resolved exclusion set — one carrier so every walk role
/// reads the same pair, no signature carries the admission policy as
/// a positional argument, and no caller can invent a policy the store
/// did not resolve. Engine-owned trees (the checkpoint journal's own
/// directory) enumerate through [`engine_entries`] instead — state the
/// engine authored wholesale, outside the vault's admission contract.
pub(in crate::codec::markdown) struct VaultWalk<'a> {
    vfs: &'a dyn Vfs,
    exclusions: &'a VaultExclusions,
}

/// The one traversal's answer, both halves of the walked tree: every
/// guarded `.md` node path (with its stat) and every generated-view
/// path, each half in the one global path order. The traversal's
/// SHAPE is spelled once — both halves classified in one pass per
/// directory, on both platforms — while each public accessor
/// ([`VaultWalk::paths`], [`VaultWalk::vault`],
/// [`VaultWalk::view_paths`]) is one walk of the tree returning its
/// own half: a caller that needs both classes walks twice, by
/// design — the checkpoint's census and its post-apply view prune
/// read the tree at two different moments, before and after the
/// apply writes.
struct Walked {
    paths: Vec<WalkedPath>,
    views: Vec<String>,
}

impl<'a> VaultWalk<'a> {
    /// The one constructor: a vault root's VFS and the exclusion set
    /// its store resolved.
    pub(in crate::codec::markdown) fn new(
        vfs: &'a dyn Vfs,
        exclusions: &'a VaultExclusions,
    ) -> Self {
        Self { vfs, exclusions }
    }

    /// The vault root's VFS this context walks — for the guard
    /// predicate's crc fallback beside the walk (`vault.rs`), which
    /// reads the bytes of a walked entry the stats cannot prove.
    pub(super) fn vfs(&self) -> &'a dyn Vfs {
        self.vfs
    }

    /// The one traversal, both halves: every guarded `.md` entry
    /// (root classification derived at the push site) and every
    /// generated-view path, with each half's global sort. The mode
    /// follows the value that decides whether concurrency pays — the
    /// worker count: more than one worker runs the concurrent walk
    /// (`queue`); a single worker — wasm32, or a native host whose
    /// available parallelism is one — runs the serial recursion
    /// ([`Self::walk_dir`]), never a queue, a lock, and a spawned
    /// thread for a serial walk. Both modes share the one enumeration
    /// and classifier and stop at the same first failure under the DFS
    /// visit order, so the answer is the same either way.
    fn walked(&self) -> Result<Walked> {
        // The sort is the entry's own, once: both modes return
        // traversal order (the concurrent pass's merge order is whatever
        // the workers finished in; the serial recursion's is
        // parent-then-siblings), and the entry imposes the one global
        // path order every consumer reads — each half its own sort.
        let mut walked = self.traverse()?;
        walked.paths.sort_by(|a, b| a.path.cmp(&b.path));
        walked.views.sort();
        Ok(walked)
    }

    /// The traversal in its own order, mode chosen by worker count: a
    /// native host with more than one worker takes the concurrent walk;
    /// every other host — a single-worker native host, and wasm32,
    /// which has no concurrent walk at all — falls through to the
    /// serial recursion. No platform carries an impossible branch.
    fn traverse(&self) -> Result<Walked> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let workers = queue::walk_workers();
            if workers > 1 {
                return self.walked_concurrent(workers);
            }
        }
        let mut walked = Walked {
            paths: Vec::new(),
            views: Vec::new(),
        };
        self.walk_dir("", &mut walked)?;
        Ok(walked)
    }

    /// The serial recursion (the single-worker mode; more workers run
    /// the concurrent traversal over the same [`Self::entries`]): every
    /// non-hidden, non-reserved `.md` is a node file; the only
    /// root/label difference — whether the file loads under the
    /// implicit `:Vault` label (ADR-0406 §2) — is derived where it is
    /// pushed, never threaded as a mode flag. Depth-first, so its first
    /// failure is the one the concurrent verdict selects.
    fn walk_dir(&self, dir: &str, walked: &mut Walked) -> Result<()> {
        let entries = self.entries(dir)?;
        classify(entries.files, walked);
        for subdir in entries.dirs {
            self.walk_dir(&subdir, walked)?;
        }
        Ok(())
    }

    /// The node-path half of the one traversal — the paths-only walk
    /// the byte-sum twin (`snapshot_data_bytes`) consumes: no bytes
    /// fetched, the stats read from the walked entries themselves.
    pub(in crate::codec::markdown) fn paths(&self) -> Result<Vec<WalkedPath>> {
        Ok(self.walked()?.paths)
    }

    /// The one entry enumeration this context binds its VFS and
    /// resolved admission set to: names sorted for deterministic
    /// order, hidden entries skipped, excluded paths skipped
    /// (ADR-0804 — before the stat, so an excluded entry's shape
    /// refuses nothing), symlinked entries refused — yielding each
    /// surviving entry with its stat, split into the directories and
    /// files of [`WalkedEntries`], so every walker keeps only its own
    /// tail (node classification, view collection, or directory
    /// pruning) and the dir/file decision exists once, here.
    fn entries(&self, dir: &str) -> Result<WalkedEntries> {
        let mut entries = WalkedEntries {
            dirs: Vec::new(),
            files: Vec::new(),
        };
        for entry in visible_sorted_entries(self.vfs, dir)? {
            // An excluded path is not vault content to the engine — skipped
            // before the stat, exactly like a hidden entry, and a directory
            // excluded here is never pushed to any walker, so its subtree
            // is never visited, stated, or refused (ADR-0804).
            if self.exclusions.excludes(&entry) {
                continue;
            }
            // The admitted verdict's two roles — `admit` owns every
            // entry-level refusal, so no impossible shape is
            // representable here.
            match admit(self.vfs, &entry)? {
                Admitted::Dir => entries.dirs.push(entry),
                Admitted::File(meta) => entries.files.push(WalkedPath { path: entry, meta }),
            }
        }
        Ok(entries)
    }

    /// Read every walked entry. The one read pass — no other vault walk
    /// fetches bytes. The serial and striped implementations live in
    /// [`read`]; this entry owns the ordering contract they fold under.
    pub(in crate::codec::markdown) fn vault(&self) -> Result<Vec<VaultFile>> {
        let paths = self.walked()?.paths;
        read::read_walked(self.vfs, &paths)
    }

    /// Every generated-view file present on disk — the view half of the
    /// one traversal (the reserved names at any depth), the class the
    /// checkpoint's deletion phase diffs against the views it rendered,
    /// so a stale view is deleted by class membership, never by
    /// re-deriving label directories from the guarded manifest. A view
    /// under an excluded path is not on-disk engine content (ADR-0804)
    /// and never joins the class.
    pub(in crate::codec::markdown) fn view_paths(&self) -> Result<Vec<String>> {
        Ok(self.walked()?.views)
    }

    /// Remove label directories that no longer hold node files or
    /// views. Only empty directories go — a directory with attachments
    /// (non-markdown files) is vault content the engine does not own,
    /// and an excluded directory is outside the engine's surface
    /// entirely (ADR-0804): never pruned, never even descended into.
    pub(in crate::codec::markdown) fn prune_empty_dirs(&self) -> Result<()> {
        // The vault root is never a removal candidate: the entry
        // enumerates it once and hands each subdirectory to the
        // recursion, which may then assume every directory it receives
        // is one.
        for subdir in self.entries("")?.dirs {
            self.prune_dir(&subdir)?;
        }
        Ok(())
    }

    /// The pruning traversal, post-order: each directory is considered
    /// only after its children, so a nested directory emptied by its own
    /// pruning goes too — deepest-first for free, with no
    /// collected-then-sorted directory list. The emptiness proof is a
    /// fresh listing: hidden entries are skipped by the enumeration but
    /// are vault content that keeps their directory alive.
    fn prune_dir(&self, dir: &str) -> Result<()> {
        // The enumeration owns the dir/file decision; this walker keeps
        // only its own tail (recurse the directories, prune the empty
        // ones post-order).
        for subdir in self.entries(dir)?.dirs {
            self.prune_dir(&subdir)?;
        }
        if self.vfs.list_dir(dir)?.is_empty() {
            self.vfs
                .remove_dir_all(dir)
                .map_err(|e| md::vault_error(format!("removing empty directory {dir}: {e}")))?;
        }
        Ok(())
    }
}

/// The engine-owned tree's entry enumeration: the checkpoint journal's
/// own directory, enumerated with no admission policy — every entry
/// under it is engine-authored restorable state, never vault content
/// the exclusion contract governs (ADR-0804's set belongs to the vault
/// walk). The carrier rule holds here too — this is the one sanctioned
/// none-carrier spelling, a walk over `VaultExclusions::none()`, never
/// a free signature taking the policy as a positional pair. Returns
/// the same dir/file split the vault walk consumes.
pub(in crate::codec::markdown) fn engine_entries(
    vfs: &dyn Vfs,
    dir: &str,
) -> Result<WalkedEntries> {
    VaultWalk::new(vfs, &VaultExclusions::none()).entries(dir)
}

/// One directory's tail over the enumeration's file half: the node
/// files and the generated views into the traversal's one answer —
/// the two engine-owned classes, mutually exclusive by the admission
/// rule (a node file is never a reserved view name), one pass over
/// the half. Both platform traversals call it; the dir/file decision
/// stays the enumeration's own.
fn classify(files: Vec<WalkedPath>, walked: &mut Walked) {
    for file in files {
        if is_node_file(&file.path) {
            walked.paths.push(file);
        } else if path_is_view(&file.path) {
            walked.views.push(file.path);
        }
    }
}

/// Visible (non-hidden) children of `dir` in sorted order — the one
/// entry listing shared by the vault walk's enumeration and the
/// unbootstrapped vault evidence probe ([`has_node_file`]).
fn visible_sorted_entries(vfs: &dyn Vfs, dir: &str) -> Result<Vec<String>> {
    let mut names = vfs.list_dir(dir)?;
    names.sort();
    Ok(names
        .into_iter()
        .map(|name| virt_join(dir, &name))
        .filter(|entry| !is_hidden(entry))
        .collect())
}

/// One directory's walked children in the enumeration's sorted order,
/// split by the one kind→role decision the enumeration itself owns:
/// the subdirectories a walker descends into and the plain files it
/// classifies, each file the walk's one named entry shape
/// ([`WalkedPath`]: path and stat) — never a bare pair rebuilt into it
/// downstream. [`engine_entries`] hands the same shape to the
/// journal's engine-owned tree.
pub(in crate::codec::markdown) struct WalkedEntries {
    pub(in crate::codec::markdown) dirs: Vec<String>,
    pub(in crate::codec::markdown) files: Vec<WalkedPath>,
}

/// Whether `vfs` holds at least one non-hidden, non-reserved `.md` node file
/// anywhere under the root.
///
/// The walk short-circuits on the first node file, skips hidden entries
/// (`is_hidden`), and never follows symlinks or special entries: a symlink
/// whose name satisfies `is_node_file` counts as vault evidence so the
/// subsequent vault walk surfaces its typed symlink refusal rather than
/// falling through to "not an existing database"; non-node symlinks and
/// special entries are skipped. The kind→role decision here is therefore
/// deliberately not the enumeration's (which refuses symlinks outright):
/// this probe's evidence tail treats a node-named symlink as a file.
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::codec::markdown) fn has_node_file(vfs: &dyn Vfs) -> Result<bool> {
    let mut queue = VecDeque::from([String::new()]);
    while let Some(dir) = queue.pop_front() {
        for entry in visible_sorted_entries(vfs, &dir)? {
            match vfs.metadata(&entry)?.kind {
                VfsEntryKind::Dir => queue.push_back(entry),
                VfsEntryKind::File | VfsEntryKind::Symlink if is_node_file(&entry) => {
                    return Ok(true);
                }
                VfsEntryKind::File | VfsEntryKind::Symlink | VfsEntryKind::Other => {}
            }
        }
    }
    Ok(false)
}

/// An admitted entry's role — the only two shapes a vault holds. The
/// refusal ([`admit`]) decides the whole `VfsEntryKind` vocabulary, so
/// a consumer matches two variants and an impossible shape is never
/// representable, let alone silently dropped.
enum Admitted {
    Dir,
    /// A plain file, with the stat the walk's one metadata fetch took.
    File(VfsMeta),
}

/// A vault is a hand-authored folder of plain files and directories; a
/// symlinked entry would redirect the store's read, write, and delete
/// surface outside the vault root, so it is refused before any of the
/// three can reach it — and a FIFO, socket, or device entry is not
/// vault content either, refused at the walk with its own shape named,
/// never deferred to a later open's regular-file check. The one
/// exhaustive match over the kind vocabulary, then the name grammar:
/// every entry-level refusal lives here, and the surviving verdict is
/// the entry's [`Admitted`] role.
fn admit(vfs: &dyn Vfs, entry: &str) -> Result<Admitted> {
    let meta = vfs.metadata(entry)?;
    let admitted = match meta.kind {
        VfsEntryKind::Dir => Admitted::Dir,
        VfsEntryKind::File => Admitted::File(meta),
        VfsEntryKind::Symlink => {
            return Err(md::vault_error(format!(
                "vault entry {entry} is a symlink; \
                 a markdown vault refuses symlinked entries"
            )))
        }
        VfsEntryKind::Other => {
            return Err(md::vault_error(format!(
                "vault entry {entry} is not a plain file or directory; \
                 a markdown vault holds only those"
            )))
        }
    };
    // A C0/DEL control byte in a NODE file's name is not vault content:
    // the name grammar's own set (the sanitizer's), refused at the walk
    // — such a name can never round-trip (sanitize replaces the bytes
    // on every write), so it fails closed like the symlink and FIFO
    // shapes rather than loading as a node whose key no value can ever
    // match. Scoped to the entries the walk would load: a foreign
    // non-`.md` name the engine never reads (macOS custom-icon `Icon\r`
    // files, extraction residue) is skipped like any other non-node
    // entry, never fatal to the walk.
    if is_node_file(entry) && file_name(entry).chars().any(md::is_c0_del) {
        return Err(md::vault_error(format!(
            "vault entry {entry} carries a control byte in its name; \
             a markdown vault holds printable names only"
        )));
    }
    Ok(admitted)
}

fn is_hidden(path: &str) -> bool {
    file_name(path).starts_with('.')
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::vfs::MemoryVfs;

    /// The two traversal modes are one answer: the serial recursion
    /// (the single-worker mode — wasm32, or a native host whose
    /// available parallelism is one) and the concurrent walk return the
    /// same node paths and the same views, in the same global order, so
    /// the worker count changes cost and never the result. A host with
    /// many cores never takes the serial mode on its own; this pin is
    /// its native coverage.
    #[test]
    fn the_serial_and_concurrent_modes_walk_the_same_tree() {
        let vfs = MemoryVfs::new();
        for path in [
            "Root.md",
            "index.md",
            "Person/Ada.md",
            "Person/Grace.md",
            "Person/index.md",
            "Person/notes.txt",
            "Team/deep/er/Core.md",
            "inbox/Clip.md",
            ".hidden/Skip.md",
        ] {
            crate::atomic_write(&vfs, path, b"---\n---\n").unwrap();
        }
        let exclusions = VaultExclusions::of(&["inbox".to_string()]);
        let walk = VaultWalk::new(&vfs, &exclusions);
        let sorted = |mut walked: Walked| {
            walked.paths.sort_by(|a, b| a.path.cmp(&b.path));
            walked.views.sort();
            (
                walked.paths.into_iter().map(|p| p.path).collect::<Vec<_>>(),
                walked.views,
            )
        };
        let mut serial = Walked {
            paths: Vec::new(),
            views: Vec::new(),
        };
        walk.walk_dir("", &mut serial).unwrap();
        let serial = sorted(serial);
        let concurrent = sorted(walk.walked_concurrent(4).unwrap());
        assert_eq!(serial, concurrent);
        // And the answer is the tree's: excluded and hidden paths out,
        // views in their own half, non-markdown files in neither.
        assert_eq!(
            serial.0,
            [
                "Person/Ada.md",
                "Person/Grace.md",
                "Root.md",
                "Team/deep/er/Core.md"
            ]
        );
        assert_eq!(serial.1, ["Person/index.md", "index.md"]);
    }
}
