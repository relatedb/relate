//! The `--snapshot-format` codec resolution (ADR-0834 §2): the installed
//! codec a requested format names, or the one a folder store's sidecar
//! records, and its launch. The lookup reads the registry, never a path
//! the sidecar could name, so only a package installed on this machine
//! ever runs. The open plan (`load::resolve`) sequences these steps.

use std::path::Path;
use std::sync::Arc;

use relate_formatter::sanitize_error_text;

use super::{CodecBridge, SharedCodec, CODEC_DEADLINE};
use crate::exit_class::ClassedError;
use crate::extensions::manifest::PackagePayload;
use crate::extensions::registry::{CodecEntry, PackageRegistry};

/// The installed codec declaring the requested `format`; an unknown one
/// is the flag's unknown-value refusal, naming the built-in codecs and the
/// installed formats.
pub(crate) fn requested(format: &str) -> Result<CodecEntry, ClassedError> {
    let registry = load_registry()?;
    registry
        .codec(format)
        .ok_or_else(|| ClassedError::usage(unknown_format(format, &registry)))
}

/// The installed codec the folder store at `db_path` records; `None` for
/// any other store or a memory target.
pub(crate) fn recorded(db_path: &str) -> Result<Option<CodecEntry>, ClassedError> {
    let runtime = |e: relate::Error| ClassedError::runtime(e.to_string());
    let Some(path) = relate_storage::local_uri_path(db_path).map_err(runtime)? else {
        return Ok(None);
    };
    let Some(format) = relate_storage::recorded_folder_codec(Path::new(path)).map_err(runtime)?
    else {
        return Ok(None);
    };
    let registry = load_registry()?;
    match registry.codec(&format) {
        Some(entry) => Ok(Some(entry)),
        None => Err(not_installed(db_path, &format)),
    }
}

/// The refusal for a recorded format no installed codec declares (exit 2).
fn not_installed(db_path: &str, format: &str) -> ClassedError {
    ClassedError::usage(format!(
        "the store at {db_path} is a folder store written by codec '{}', and no installed codec \
         extension declares that format (relate extension list prints the installed set)",
        sanitize_error_text(format)
    ))
}

/// Launch an installed codec: its manifest's protocol must be the one
/// this host speaks, and its handshake must pass.
pub(crate) fn launch(entry: &CodecEntry) -> Result<SharedCodec, ClassedError> {
    let runtime =
        |e: String| ClassedError::runtime(format!("codec '{}': {e}", entry.manifest.name));
    entry
        .manifest
        .check_protocol()
        .map_err(|mismatch| runtime(mismatch.to_string()))?;
    let bridge = CodecBridge::connect(entry, CODEC_DEADLINE).map_err(runtime)?;
    Ok(Arc::new(bridge))
}

fn load_registry() -> Result<PackageRegistry, ClassedError> {
    PackageRegistry::load().map_err(|e| ClassedError::usage(e.to_string()))
}

/// The flag's unknown-value text with the installed codecs' formats.
fn unknown_format(format: &str, registry: &PackageRegistry) -> String {
    let installed: Vec<&str> = registry.codec_formats().collect();
    crate::snapshot_codecs::unknown_format(format, Some(&installed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit_class::ExitClass;
    use crate::extensions::manifest::CodecManifest;
    use crate::extensions::registry::Entry;

    #[test]
    fn launch_refuses_a_manifest_of_another_protocol_before_the_spawn() {
        let entry = Entry {
            package_dir: "/nonexistent".into(),
            manifest: CodecManifest {
                name: "names-codec".to_string(),
                version: "0.3.0".to_string(),
                protocol: "relate-codec/2".to_string(),
                format: "names".to_string(),
                executable: "codec.sh".into(),
            },
        };
        let err = launch(&entry).expect_err("a refusal");
        assert_eq!(err.class, ExitClass::Runtime, "{err}");
        assert_eq!(
            err.to_string(),
            "codec 'names-codec': package 'names-codec' 0.3.0 speaks protocol 'relate-codec/2', \
             but this host speaks 'relate-codec/1'"
        );
    }

    #[test]
    fn a_plain_directory_and_a_memory_target_record_no_codec() {
        let dir = tempfile::tempdir().unwrap();
        assert!(recorded(dir.path().to_str().unwrap()).unwrap().is_none());
        assert!(recorded(":memory:").unwrap().is_none());
    }

    #[test]
    fn a_remote_target_is_an_error_not_a_plain_store() {
        let err = recorded("s3://bucket/store").expect_err("a refusal");
        assert_eq!(err.class, ExitClass::Runtime, "{err}");
        assert!(err.to_string().contains("s3://"), "{err}");
    }

    #[test]
    fn a_recorded_codec_that_is_not_installed_names_the_store_sanitized() {
        let err = not_installed("./db", "li\nnes");
        assert_eq!(err.class, ExitClass::Usage, "{err}");
        assert!(
            err.to_string()
                .starts_with("the store at ./db is a folder store written by codec 'li nes'"),
            "{err}"
        );
    }
}
