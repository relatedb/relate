//! The codec package's runtime stage (ADR-0834): the `relate-codec/1`
//! session the bridge runs at every open, as the check's `initialize`
//! stage.

use std::time::Duration;

use relate_formatter::sanitize_error_text;
use relate_wire::codec::CODEC_PROTOCOL;

use super::{Failure, Stage};
use crate::extensions::codec::CodecBridge;
use crate::extensions::registry::CodecEntry;

/// A codec's runtime stage: the `relate-codec/1` session the bridge runs
/// at every open, `initialize` answered under the package's name.
pub(super) fn stage_initialize(
    entry: &CodecEntry,
    deadline: Duration,
    lines: &mut Vec<String>,
) -> Result<(), Failure> {
    let bridge = CodecBridge::connect(entry, deadline)
        .map_err(|detail| Failure::at(Stage::Initialize, detail))?;
    lines.push(format!(
        "initialize: ok ({CODEC_PROTOCOL}, format {}, files {})",
        sanitize_error_text(&entry.manifest.format),
        sanitize_error_text(&bridge.file_extensions().join(", "))
    ));
    Ok(())
}
