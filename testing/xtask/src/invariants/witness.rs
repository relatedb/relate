//! The release witness (ADR-0983): the 32-byte marker `invariant.rs`
//! embeds when the switch cfg is on, the byte search that proves a built
//! artifact free of it, and the refusal `check-package` applies to a
//! build environment that would put it there.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use super::SWITCH_CFG;

/// The marker bytes: `WITNESS` in `relate-core/src/invariant.rs`. A test
/// compiles that file under the cfgs and finds exactly these bytes.
pub(crate) const MARKER: [u8; 32] = *b"RELATE-UNCHECKED-INVARIANTS-v1\0\0";

/// Whether `bytes` contain the marker.
pub(crate) fn contains_marker(bytes: &[u8]) -> bool {
    bytes.windows(MARKER.len()).any(|window| window == MARKER)
}

/// The marker search over named files: one violation line per file that
/// carries it. A file that cannot be read is an error, never a pass.
pub(crate) fn scan_files(paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut violations = Vec::new();
    for path in paths {
        if file_has_marker(path)? {
            violations.push(format!(
                "{}: carries the unchecked-invariants witness: built with the \
                 `{SWITCH_CFG}` cfg, which no release artifact may be",
                path.display()
            ));
        }
    }
    Ok(violations)
}

/// Whether one file carries the marker. Artifacts are local build outputs
/// the caller names, read whole.
pub(crate) fn file_has_marker(path: &Path) -> Result<bool, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(contains_marker(&bytes))
}

/// Whether an environment variable carries rustflags cargo applies to a
/// build: `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`
/// and `CARGO_TARGET_<triple>_RUSTFLAGS`.
fn is_rustflags_var(name: &str) -> bool {
    matches!(
        name,
        "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS"
    ) || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))
}

/// The refusal: an environment whose rustflags name the switch cfg (the
/// acknowledgement cfg contains its name, so one substring covers both)
/// cannot package a release.
pub(crate) fn refuse_switch_in_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<(), String> {
    for (name, value) in vars {
        let name = name.to_string_lossy();
        if is_rustflags_var(&name) && value.to_string_lossy().contains(SWITCH_CFG) {
            return Err(format!(
                "{name} names the `{SWITCH_CFG}` cfg: a package built for release must keep \
                 every invariant check (ADR-0983); unset it"
            ));
        }
    }
    Ok(())
}
