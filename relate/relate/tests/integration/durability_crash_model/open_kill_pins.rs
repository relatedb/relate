//! Decisions for the WAL directory and outcome of a killed `Database` open
//! (ADR-1011). Rows and WAL directory listings are held strictly equal to a
//! clean open's (exact segment count, zero litter); [`decide_open_outcome`]
//! excuses only a kill that hit best-effort cleanup of `*.tmp-*` leftovers or
//! obsolete `nodes/*.parquet` snapshot parts.

use relate_test_support::crash_vfs::RefusedCall;

/// The segment files of a WAL directory listing.
fn segments(listing: &[String]) -> usize {
    listing.iter().filter(|name| name.ends_with(".log")).count()
}

/// The WAL directory of the open after a kill must match a clean open's
/// segment count and exact listing (zero litter).
pub(super) fn decide_open(after: &[String], clean: &[String]) -> Result<(), String> {
    let (have, want) = (segments(after), segments(clean));
    if have != want {
        return Err(format!(
            "the open after a kill inside the open lists {have} wal segments, a clean open lists {want}: engine defect, file it with this sequence"
        ));
    }
    if after != clean {
        return Err(format!(
            "the open after a kill inside the open lists {after:?}, a clean open lists {clean:?}: engine defect, file it with this sequence"
        ));
    }
    Ok(())
}

/// How the open under a kill ended, judged by [`decide_open_outcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenOutcome {
    /// The open succeeded and the process lived, or the open failed because
    /// the process died.
    Consistent,
    /// The open succeeded although the process died: the call the kill hit
    /// was the best-effort removal of a leftover temporary file or of an obsolete
    /// snapshot part, whose failure the open does not report.
    SwallowedCleanup,
}

/// Exactly 32 lowercase hexadecimal characters: the token the engine appends
/// to a temporary name and puts in a snapshot part's generation.
fn is_lower_hex_32(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A temporary file the engine's atomic write leaves: the FINAL path
/// component is `<non-empty stem>.tmp-<32 lowercase hex>`, nothing looser (a
/// `.tmp-` in a directory component, or a near-miss suffix, is no temporary).
/// A WAL segment's temporary is not one: any file under `wal/` is judged by
/// [`decide_open`] against a clean open's WAL listing.
fn is_engine_temp(path: &str) -> bool {
    if path.starts_with("wal/") {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once(".tmp-")
        .is_some_and(|(stem, hex)| !stem.is_empty() && is_lower_hex_32(hex))
}

/// A canonical snapshot id: decimal digits, no leading zero.
fn is_canonical_id(text: &str) -> bool {
    !text.is_empty()
        && (text.len() == 1 || !text.starts_with('0'))
        && text.bytes().all(|b| b.is_ascii_digit())
}

/// A snapshot node part: `nodes/<lo>-<hi>[-<32 hex generation>].parquet`
/// directly in that directory, with canonical ids and `hi > lo`.
fn is_node_part(path: &str) -> bool {
    let Some(file) = path.strip_prefix("nodes/") else {
        return false;
    };
    let Some(stem) = file.strip_suffix(".parquet") else {
        return false;
    };
    let mut fields = stem.split('-');
    let (Some(lo), Some(hi)) = (fields.next(), fields.next()) else {
        return false;
    };
    let ids = is_canonical_id(lo)
        && is_canonical_id(hi)
        && matches!((lo.parse::<i64>(), hi.parse::<i64>()), (Ok(l), Ok(h)) if h > l);
    let generation = fields.next().is_none_or(is_lower_hex_32);
    ids && generation && fields.next().is_none()
}

/// The names whose removal the open does not report: an engine temporary
/// file, or a part directly under `nodes/`, the one snapshot directory a
/// swallowed removal was seen in (`relationships/` and `ontology/` parts are
/// never permitted: none was seen).
fn is_best_effort_cleanup(path: &str) -> bool {
    is_engine_temp(path) || is_node_part(path)
}

/// An open that fails exactly when the process died is the rule. The one
/// exception is an open whose killed call (the mutating call the kill hit,
/// which the disk never served, so it is not the trace's last event) is a
/// removal of `*.tmp-*` leftovers or of obsolete snapshot parts (`nodes/`
/// `*.parquet`) only: that cleanup is best effort, so the open returns `Ok`
/// over a dead process (the second open and its comparison with a clean open
/// still judge what the disk holds). Any other success over a dead process,
/// an open failing on its own, or a killed call that is not such a removal
/// (another operation, or a removal of any other name), is a finding.
pub(super) fn decide_open_outcome(
    attempt_ok: bool,
    died: bool,
    killed_call: Option<&RefusedCall>,
) -> Result<OpenOutcome, String> {
    match (attempt_ok, died) {
        (true, false) | (false, true) => Ok(OpenOutcome::Consistent),
        (true, true) => match killed_call {
            Some(RefusedCall::Remove { paths })
                if !paths.is_empty() && paths.iter().all(|p| is_best_effort_cleanup(p)) =>
            {
                Ok(OpenOutcome::SwallowedCleanup)
            }
            _ => Err(format!(
                "the open reported success while the process died, and the call the kill hit was not a removal of temporary files or obsolete snapshot parts only (killed call: {killed_call:?}): only a swallowed best-effort removal of `*.tmp-*` leftovers or snapshot `nodes/` `*.parquet` parts is permitted"
            )),
        },
        (false, false) => Err("the open failed on its own, with no kill fired inside it".to_string()),
    }
}
