//! The folder codec e2e kit (ADR-0834, ADR-0837, ADR-0863): the test-only
//! `lines` codec child (`testing/relate-codec-fixture`) built and installed
//! through the real `extension install --from` into one shared
//! `$XDG_CONFIG_HOME`, the `relate` invocation against a folder store, and
//! the store's WAL bytes — shared by the folder-codec, commit-gate and
//! served-folder suites, so each policy has one copy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::OnceLock;

use relate_test_support::fs_snapshot::{snapshot_tree, EntrySnapshot};
use serde_json::Value;

use super::build::cargo_bin;
use super::extensions::{package_from_built, xdg_root};
use super::{run_cli, CliRunOptions as Opts};

const LINES_MANIFEST: &str =
    include_str!("../../../../testing/relate-codec-fixture/package/extension.json");

/// The `lines` fixture's package name (its bin's name too).
const LINES_PACKAGE: &str = "lines-codec";

/// One isolated `$XDG_CONFIG_HOME` with the `lines` fixture codec installed
/// through the real `extension install --from`, shared by the binary.
pub fn installed_xdg() -> &'static str {
    static XDG: OnceLock<(tempfile::TempDir, String)> = OnceLock::new();
    let (_, xdg) = XDG.get_or_init(|| {
        let (home, xdg) = xdg_root();
        let source = lines_source(home.path());
        let (status, stdout, stderr) = run_cli(
            Opts::new(&[
                "extension",
                "install",
                LINES_PACKAGE,
                "--from",
                source.to_str().unwrap(),
            ])
            .with_envs(&[("XDG_CONFIG_HOME", xdg.as_str())]),
        );
        assert!(
            status.success(),
            "install {LINES_PACKAGE}: {stdout}{stderr}"
        );
        (home, xdg)
    });
    xdg
}

/// A `--from` source directory of the `lines` fixture codec under `root`:
/// the committed manifest, its executable patched to the built child's
/// platform file name, and the child.
pub fn lines_source(root: &Path) -> PathBuf {
    let built = cargo_bin("relate-codec-fixture", LINES_PACKAGE);
    let dir = root.join(format!("src-{LINES_PACKAGE}"));
    package_from_built(&dir, LINES_MANIFEST, &built);
    dir
}

/// `relate -d <db> --format json <extra>` under `xdg`.
pub fn relate(xdg: &str, db: &Path, extra: &[&str]) -> (ExitStatus, String, String) {
    let mut args = vec!["-d", relate_test_support::uri(db), "--format", "json"];
    args.extend_from_slice(extra);
    run_cli(Opts::new(&args).with_envs(&[("XDG_CONFIG_HOME", xdg)]))
}

/// [`relate`] that must succeed, answering its rows.
pub fn run_ok(xdg: &str, db: &Path, extra: &[&str]) -> Value {
    let (status, stdout, stderr) = relate(xdg, db, extra);
    assert!(status.success(), "{extra:?}: {stdout}{stderr}");
    rows(&stdout)
}

/// The `data` rows of one JSON-format run.
pub fn rows(stdout: &str) -> Value {
    super::json_of(stdout)["data"].clone()
}

/// Write `text` to `path` under `root`, creating its directories.
pub fn write(root: &Path, path: &str, text: &str) {
    relate_test_support::write_file(&root.join(path), text.as_bytes());
}

/// The text of `path` under `root`.
pub fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap()
}

/// The folder store's WAL tree, byte for byte.
pub fn wal_bytes(db: &Path) -> BTreeMap<String, EntrySnapshot> {
    snapshot_tree(&db.join(relate::SnapshotCodecKind::Folder.wal_dir()))
}
