//! The markdown vault's guarded class (ADR-0406 §4): which files the
//! sidecar family's shared walk guards as node files, which it collects
//! as generated views, and the vault's own walk-derived facts (a
//! walked file's stem and root placement, the unbootstrapped-vault
//! evidence probe).

use relate_core::Error;
use relate_markdown as md;

use super::super::exclude::VaultExclusions;
use super::super::sidecar::{
    file_name, GuardedClass, SidecarFamily, SidecarMember, SidecarVoice, WalkScope, WalkedPath,
};
use super::record::MarkdownRecord;

/// The markdown vault's guarded class: the node files — every visible
/// `.md` that is not a reserved generated view — with the views as the
/// class's regenerated half — under the vault's resolved
/// `markdown.exclude` set (ADR-0804): the session's set at the load,
/// the dirty-WAL guard and the checkpoint census; [`Self::ALL`], no
/// exclusions, where the class only reads, writes or recovers the
/// sidecar.
pub(super) struct NodeFiles<'a> {
    exclusions: &'a VaultExclusions,
}

impl NodeFiles<'static> {
    /// Every node file: the class under no exclusion set.
    pub(super) const ALL: Self = NodeFiles {
        exclusions: VaultExclusions::empty(),
    };
}

impl<'a> NodeFiles<'a> {
    /// The node files outside `exclusions`.
    pub(super) fn under(exclusions: &'a VaultExclusions) -> Self {
        Self { exclusions }
    }
}

impl SidecarVoice for NodeFiles<'_> {
    fn member(&self) -> SidecarMember {
        SidecarMember::Markdown
    }

    fn error(&self, message: String) -> Error {
        md::vault_error(message)
    }
}

impl GuardedClass for NodeFiles<'_> {
    fn admits(&self, path: &str) -> bool {
        is_node_file(path)
    }

    fn is_view(&self, path: &str) -> bool {
        path_is_view(path)
    }

    fn scope(&self) -> WalkScope {
        WalkScope::Visible
    }

    fn exclusions(&self) -> &VaultExclusions {
        self.exclusions
    }
}

impl SidecarFamily for NodeFiles<'_> {
    type Ext = MarkdownRecord;
}

/// The reserved-view name class, over the walk's own `file_name`
/// extractor — the one spelling of the predicate, consulted by the
/// node-file filter, the view walk, and the checkpoint's deletion-phase
/// pruning.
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

/// The walked node file's name stem: the on-disk path minus `.md`
/// (nested key paths keep their `/` separators) — the *filename* fact,
/// distinct from the `Label/name` vault key load derives from it.
pub(super) fn stem(walked: &WalkedPath) -> &str {
    walked
        .path
        .strip_suffix(".md")
        .expect("walked vault paths end in .md")
}

/// A root file — loaded under the implicit `:Vault` label (ADR-0406
/// §2): precisely a vault-relative path holding no `/`. The fact is
/// asked of the path, never a flag stored beside it.
pub(super) fn root_file(walked: &WalkedPath) -> bool {
    !walked.path.contains('/')
}

/// Whether `vfs` holds at least one non-hidden, non-reserved `.md` node file
/// anywhere under the root.
///
/// The walk short-circuits on the first node file, skips hidden entries,
/// and never follows symlinks or special entries: a symlink whose name
/// satisfies `is_node_file` counts as vault evidence so the subsequent
/// vault walk surfaces its typed symlink refusal rather than falling
/// through to "not an existing database"; non-node symlinks and special
/// entries are skipped. The kind→role decision here is therefore
/// deliberately not the enumeration's (which refuses symlinks outright):
/// this probe's evidence tail treats a node-named symlink as a file.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn has_node_file(vfs: &dyn crate::Vfs) -> relate_core::Result<bool> {
    use crate::vfs::VfsEntryKind;
    let mut queue = std::collections::VecDeque::from([String::new()]);
    while let Some(dir) = queue.pop_front() {
        for entry in super::super::sidecar::visible_sorted_entries(vfs, &dir)? {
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
