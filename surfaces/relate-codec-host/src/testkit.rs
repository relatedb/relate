//! The crate's fixture kit: codec packages installed under a temp
//! extensions directory, their manifests and their shell children.

use std::path::{Path, PathBuf};

use crate::registry::{CodecEntry, CodecRegistry, EXTENSIONS_DIR, MANIFEST_FILE};

/// A codec manifest for `name` declaring `format`, its child `codec.sh`.
pub(crate) fn codec_manifest(name: &str, format: &str) -> String {
    format!(
        r#"{{"kind":"codec","name":"{name}","version":"0.3.0","protocol":"relate-codec/1","format":"{format}","executable":"codec.sh"}}"#
    )
}

/// A codec child answering `initialize` as `name` `version`, then running
/// `body` with the second request line in `$line`.
pub(crate) fn codec_child_as(name: &str, version: &str, body: &str) -> String {
    format!(
        r#"read -r line
echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocol":"relate-codec/1","codec":{{"name":"{name}","version":"{version}","fileExtensions":["names"]}}}}}}'
read -r line || exit 0
{body}
"#
    )
}

/// The extensions directory under `tmp`.
pub(crate) fn extensions(tmp: &tempfile::TempDir) -> PathBuf {
    tmp.path().join(EXTENSIONS_DIR)
}

/// Install a package directory carrying `manifest` under `tmp`'s
/// extensions directory, both writable by their owner alone whatever the
/// umask, returned for the caller to attach its child.
pub(crate) fn install_package(tmp: &tempfile::TempDir, dir_name: &str, manifest: &str) -> PathBuf {
    let dir = extensions(tmp).join(dir_name);
    std::fs::create_dir_all(&dir).unwrap();
    set_mode(&extensions(tmp), 0o755);
    set_mode(&dir, 0o755);
    std::fs::write(dir.join(MANIFEST_FILE), manifest).unwrap();
    dir
}

/// Set `path`'s unix permission bits; nothing elsewhere.
pub(crate) fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

/// Write one executable bash child into `dir`.
pub(crate) fn sh_fixture(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}")).unwrap();
    set_mode(&path, 0o755);
    path
}

/// The codec registry over `tmp`'s extensions directory, nothing reserved.
pub(crate) fn try_load(
    tmp: &tempfile::TempDir,
) -> Result<CodecRegistry, crate::registry::RegistryError> {
    CodecRegistry::load_at(Some(&extensions(tmp)), |_| None)
}

/// [`try_load`] of a fixture tree that must load.
pub(crate) fn load(tmp: &tempfile::TempDir) -> CodecRegistry {
    try_load(tmp).expect("a well-formed fixture loads")
}

/// The `names` codec installed with `script` as its child.
pub(crate) fn codec_with_script(script: &str) -> (tempfile::TempDir, CodecEntry) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = install_package(&tmp, "names-codec", &codec_manifest("names-codec", "names"));
    sh_fixture(&dir, "codec.sh", script);
    let entry = load(&tmp).codec("names").unwrap().clone();
    (tmp, entry)
}

pub(crate) fn wait_until(mut ready: impl FnMut() -> bool, reason: &str) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{reason}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
