//! The built-in snapshot-codec vocabulary (ADR-0163, ADR-0834 §2): the
//! codec-name parse, the accepted-name list every help row and usage-error
//! text renders, and the names a codec extension's format may never claim
//! — one owner below both the argv grammar (`flags`, `serve_args`) and the
//! extension registry, so the vocabulary cannot drift between them.

/// Parse one built-in snapshot codec name. An uncompiled choice parses
/// here and fails closed at open (ADR-0105), like every codec spelling.
/// The flag's one vocabulary owns its unknown-value error: the expected
/// list is what this build's [`codec_names`] renders — never the codec
/// parser's narrower set.
pub(crate) fn parse(value: &str) -> Result<relate::SnapshotCodecKind, relate::Error> {
    value
        .parse::<relate::SnapshotCodecKind>()
        .map_err(|_| relate::Error::storage(unknown_format(value, None)))
}

/// The flag's one unknown-value text: the built-in names this build
/// renders ([`codec_names`]), then — with the extension system, which
/// passes the installed codecs' formats — the extension-format clause.
pub(crate) fn unknown_format(value: &str, installed: Option<&[&str]>) -> String {
    let builtin = codec_names(" or ");
    match installed {
        None => format!("unknown snapshot format '{value}' (expected {builtin})"),
        Some([]) => format!(
            "unknown snapshot format '{value}' (expected {builtin}, or the format of an installed \
             codec extension; none is installed)"
        ),
        Some(formats) => format!(
            "unknown snapshot format '{value}' (expected {builtin}, or an installed codec \
             format: {})",
            formats.join(", ")
        ),
    }
}

/// The compiled-codec names, joined by `separator` — the one name
/// derivation the clone page's codec list, the `--snapshot-format` and
/// `--to-snapshot-format` help rows and their "requires" texts share.
pub(crate) fn codec_names(separator: &str) -> String {
    relate::SnapshotCodecKind::compiled()
        .iter()
        .map(|codec| codec.as_str())
        .collect::<Vec<_>>()
        .join(separator)
}

/// The built-in snapshot codec a codec extension's format would shadow
/// (ADR-0834 §2): every name [`parse`] takes as built-in, plus the
/// internal folder kind's — looked up once, on the spelling normalized the
/// way the codec parser normalizes it (trimmed, ASCII-lowercased), so no
/// spelling of a built-in passes. Read by the registry's load and the
/// install flow's pre-flight.
#[cfg(feature = "extensions")]
pub(crate) fn builtin_codec(format: &str) -> Option<relate::SnapshotCodecKind> {
    let name = format.trim().to_ascii_lowercase();
    let folder = relate::SnapshotCodecKind::Folder;
    if name == folder.as_str() {
        return Some(folder);
    }
    name.parse().ok()
}

#[cfg(all(test, feature = "extensions"))]
mod tests {
    use super::builtin_codec;
    use relate::SnapshotCodecKind;

    /// Every spelling the codec parser takes as a built-in — and the
    /// folder kind's, in the same normalization — is a built-in.
    #[test]
    fn every_spelling_of_a_builtin_is_a_builtin() {
        for (spelling, kind) in [
            ("json", SnapshotCodecKind::Json),
            (" JSON ", SnapshotCodecKind::Json),
            ("Markdown", SnapshotCodecKind::Markdown),
            ("folder", SnapshotCodecKind::Folder),
            ("Folder", SnapshotCodecKind::Folder),
            (" folder", SnapshotCodecKind::Folder),
            ("FOLDER\t", SnapshotCodecKind::Folder),
        ] {
            assert_eq!(builtin_codec(spelling), Some(kind), "{spelling:?}");
        }
        assert_eq!(builtin_codec("lines"), None);
        assert_eq!(builtin_codec("folders"), None);
    }
}
