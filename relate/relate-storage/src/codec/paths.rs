//! The store path policy (ADR-0834 §6): the store-reserved root files
//! no sidecar member guards as data or writes, the one identity fold
//! paths collide under, the hidden- and printable-name rules a walked
//! name is judged by, and the rule a path a member asks the host to
//! write or delete must pass. Codec-level, beside the exclusion set: the
//! exclusion set, the committed ontology and the sidecar family all
//! consult it.

use std::fmt;

use relate_core::STORE_CONFIG_FILE;
use relate_markdown as md;

use super::sidecar::SidecarSpelling;
use crate::codec::committed_ontology::{ONTOLOGY_JSON, ONTOLOGY_YAML};
use crate::store_config::LOADED_STORE_CONFIG_FILE;
use crate::vfs::{Vfs, VfsEntryKind};

/// The store-reserved files at the store root: the committed store
/// config and its consumed spelling (ADR-0719), and the fixed spellings
/// of the committed ontology (ADR-0837 §3). No member admits them as
/// its data and no patch writes or deletes them, whatever a codec
/// declares; a member may still guard them, by admitting them into its
/// class ([`GuardedClass::admits`](super::sidecar::GuardedClass::admits)).
const RESERVED_ROOT_FILES: [&str; 4] = [
    STORE_CONFIG_FILE,
    LOADED_STORE_CONFIG_FILE,
    ONTOLOGY_YAML,
    ONTOLOGY_JSON,
];

/// The family's one path identity relation: the case fold composed to
/// NFC (ADR-0406 §2, ADR-0647) — two paths that fold equal are one file
/// on a case-insensitive or normalizing filesystem.
pub(in crate::codec) fn fold_path(path: &str) -> String {
    md::fold_case(path)
}

/// Whether a walked entry's name is printable — no C0/DEL control byte,
/// the name grammar's control set ([`md::is_c0_del`]). The one control
/// rule the walk's entry-name refusal, a folder store's candidate set
/// and the patch-path rule share: a name carrying one can never
/// round-trip through a write.
pub(in crate::codec) fn is_printable_name(name: &str) -> bool {
    !name.chars().any(md::is_c0_del)
}

/// Whether an entry's name is hidden — a leading `.`: the one hidden
/// fact the walk's enumeration and the patch-path rule share.
pub(in crate::codec) fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// Whether a store-relative path is a store-reserved root file, under
/// the family's identity fold.
pub(in crate::codec) fn is_reserved_root_file(path: &str) -> bool {
    let folded = fold_path(path);
    RESERVED_ROOT_FILES
        .iter()
        .any(|reserved| fold_path(reserved) == folded)
}

/// The Windows device names a path segment's stem may not be, whatever
/// its extension: opening one names the device, never a file.
const DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
/// The numbered device families (`COM1`–`COM9`, `LPT1`–`LPT9`).
const NUMBERED_DEVICES: [&str; 2] = ["COM", "LPT"];

/// Why a path a member asks the host to write or delete is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::codec) enum PathRefusal {
    /// Not the canonical spelling of a root-relative file path (the
    /// VFS's own refusal, or a non-canonical spelling of an accepted
    /// path).
    NotCanonical(String),
    /// A directory segment is hidden.
    HiddenDirectory(String),
    /// The file name is an engine directory's.
    EngineDirectory(String),
    /// A segment a filesystem would refuse or alias.
    Segment {
        segment: String,
        reason: SegmentRefusal,
    },
    /// A store-reserved root file.
    Reserved,
}

/// Why one segment is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::codec) enum SegmentRefusal {
    ControlByte,
    TrailingDotOrSpace,
    DeviceName,
    ShortName,
}

impl fmt::Display for SegmentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SegmentRefusal::ControlByte => "carries a control byte",
            SegmentRefusal::TrailingDotOrSpace => "ends in a dot or a space",
            SegmentRefusal::DeviceName => "names a Windows device",
            SegmentRefusal::ShortName => "is a Windows 8.3 short-name form",
        })
    }
}

impl fmt::Display for PathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathRefusal::NotCanonical(reason) => f.write_str(reason),
            PathRefusal::HiddenDirectory(segment) => {
                write!(f, "segment '{segment}' is a hidden directory")
            }
            PathRefusal::EngineDirectory(name) => {
                write!(f, "segment '{name}' names the engine directory")
            }
            PathRefusal::Segment { segment, reason } => write!(f, "segment '{segment}' {reason}"),
            PathRefusal::Reserved => f.write_str("it names a store-reserved file"),
        }
    }
}

/// Why a store-relative path a member asks the host to write or delete
/// is refused, or `Ok` when it names a plain visible file inside the
/// store on every filesystem: a canonical root-relative path (the VFS's
/// own [`root_relative_segments`](crate::vfs::root_relative_segments)
/// rule — no absolute path, no `..`, no backslash, no `:` drive prefix
/// or alternate data stream — with no empty or `.` segment), no hidden
/// directory (a hidden file name is a plain file, ADR-0863, but never an
/// engine directory's name), no control byte, no segment a Windows host
/// would alias to another file (a trailing `.` or space, a device name,
/// an 8.3 short name's `~<digit>`), and no store-reserved root file.
pub(in crate::codec) fn check_patch_path(path: &str) -> Result<(), PathRefusal> {
    let segments = check_store_path(path)?;
    for segment in &segments {
        if let Some(reason) = segment_refusal(segment) {
            return Err(PathRefusal::Segment {
                segment: segment.to_string(),
                reason,
            });
        }
    }
    if is_reserved_root_file(path) {
        return Err(PathRefusal::Reserved);
    }
    Ok(())
}

/// The rule every store path the engine acts on must pass — a patch
/// path, and a path an on-disk journal record names, which recovery
/// writes, stats and deletes — returning its segments: a canonical
/// root-relative file path, with no hidden directory (the walk never
/// descends one, so no guarded file sits under it) and no file named
/// like an engine directory under the family's identity fold (a
/// case-insensitive filesystem lands `.RELATE` on `.relate`).
pub(in crate::codec) fn check_store_path(path: &str) -> Result<Vec<&str>, PathRefusal> {
    let segments = canonical_segments(path)?;
    let (name, dirs) = segments
        .split_last()
        .expect("a canonical path has a segment");
    if let Some(segment) = dirs.iter().find(|segment| is_hidden_name(segment)) {
        return Err(PathRefusal::HiddenDirectory(segment.to_string()));
    }
    let folded = fold_path(name);
    if SidecarSpelling::ALL
        .iter()
        .any(|spelling| fold_path(spelling.engine_dir()) == folded)
    {
        return Err(PathRefusal::EngineDirectory(name.to_string()));
    }
    Ok(segments)
}

/// The first parent directory of a store-relative `path` that is not a
/// plain directory (a symlink or junction, a file, a special entry), by
/// the VFS's no-follow metadata, or `None` when every present parent is
/// a plain directory — an absent parent ends the chain (nothing beyond
/// it exists to redirect). A read, write, stat or delete through a
/// symlinked parent would reach outside the store root, so every
/// consumer refuses before touching the path.
pub(in crate::codec) fn aliased_parent(
    vfs: &dyn Vfs,
    path: &str,
) -> relate_core::Result<Option<String>> {
    let mut parent = String::new();
    let segments: Vec<&str> = path.split('/').collect();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        if !parent.is_empty() {
            parent.push('/');
        }
        parent.push_str(segment);
        let meta = match vfs.metadata(&parent) {
            Ok(meta) => meta,
            // The no-follow stat failed: an absent parent ends the
            // chain; one that exists after all is a failure to surface.
            Err(err) if vfs.exists(&parent)? => return Err(err),
            Err(_) => return Ok(None),
        };
        if meta.kind != VfsEntryKind::Dir {
            return Ok(Some(parent));
        }
    }
    Ok(None)
}

/// The path's segments when it is the canonical spelling of a
/// root-relative file path.
fn canonical_segments(path: &str) -> Result<Vec<&str>, PathRefusal> {
    let segments = crate::vfs::root_relative_segments(path)
        .map_err(|e| PathRefusal::NotCanonical(e.to_string()))?;
    if segments.is_empty() || segments.join("/") != path {
        return Err(PathRefusal::NotCanonical(format!(
            "{path} is not a canonical root-relative file path"
        )));
    }
    Ok(segments)
}

/// Why one segment is refused, if it is.
fn segment_refusal(segment: &str) -> Option<SegmentRefusal> {
    if !is_printable_name(segment) {
        return Some(SegmentRefusal::ControlByte);
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Some(SegmentRefusal::TrailingDotOrSpace);
    }
    let stem = segment
        .split('.')
        .next()
        .expect("split yields at least one piece")
        .trim_end_matches(' ');
    if is_device_name(stem) {
        return Some(SegmentRefusal::DeviceName);
    }
    if is_short_name(segment) {
        return Some(SegmentRefusal::ShortName);
    }
    None
}

fn is_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    DEVICE_NAMES.contains(&upper.as_str())
        || NUMBERED_DEVICES.iter().any(|family| {
            upper
                .strip_prefix(family)
                .is_some_and(|digit| matches!(digit.as_bytes(), [b'1'..=b'9']))
        })
}

/// A `~` followed by a digit — the shape of a generated 8.3 short name
/// (`RELATE~1`), which a Windows host resolves to its long-named twin.
fn is_short_name(segment: &str) -> bool {
    segment
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_visible_paths_pass() {
        for path in [
            "a.txt",
            "sub/dir/b.fake",
            "Ünïcode/ok~x.txt",
            "con-notes.txt",
            ".env",
            "dir/.hidden",
            "sub/.env.local",
        ] {
            assert_eq!(check_patch_path(path), Ok(()), "{path}");
        }
    }

    #[test]
    fn escaping_aliasing_and_reserved_paths_are_refused() {
        for path in [
            "",
            "/abs.txt",
            "../up.txt",
            "a//b.txt",
            "./a.txt",
            "a/",
            "a\\b.txt",
            "C:x.txt",
            "a.txt:s",
            ".relate/manifest.json",
            ".relate",
            ".cypherlite",
            "sub/.relate",
            ".git/config",
            "dir/.hidden/a.txt",
            ".",
            "..",
            "RELATE~1/manifest.json",
            "PROGRA~2.TXT",
            "CON.txt",
            "dir/nul",
            "Com3.log",
            "lpt9",
            "aux .txt",
            "trailing.",
            "trailing ",
            "nul\0byte.txt",
            "tab\tname.txt",
            ".RELATE",
            ".Relate",
            "sub/.cypherlite",
            "relate.yaml",
            "Relate.YAML",
            "relate.loaded.yaml",
            "ontology.yaml",
            "Ontology.JSON",
        ] {
            assert!(check_patch_path(path).is_err(), "{path:?} must be refused");
        }
    }

    #[test]
    fn reserved_files_are_reserved_only_at_the_root() {
        assert!(is_reserved_root_file("relate.yaml"));
        assert!(is_reserved_root_file("RELATE.loaded.yaml"));
        assert!(is_reserved_root_file("ontology.json"));
        assert!(!is_reserved_root_file("sub/ontology.yaml"));
        assert!(!is_reserved_root_file("sub/relate.yaml"));
        assert_eq!(check_patch_path("sub/relate.yaml"), Ok(()));
    }
}
