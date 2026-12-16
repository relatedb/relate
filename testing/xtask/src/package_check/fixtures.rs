//! Cross-stage test fixtures: the closure and build evidence the stage
//! tests share. Compiled only under `cfg(test)`.

use super::evidence::BuildEvidence;
use crate::test_fixtures::{facade_publish_members, facade_workspace};
use crate::workspace::{Package, FACADE_DIR};
use std::path::{Path, PathBuf};

/// One `compiler-artifact` record for `manifest` with the given target
/// kind, serialized by `serde_json` so escaping is its business.
pub(super) fn artifact_record(manifest: &str, kind: &str) -> String {
    serde_json::json!({
        "reason": "compiler-artifact",
        "manifest_path": manifest,
        "target": { "kind": [kind] },
    })
    .to_string()
}

/// The four closure members the verification fixture mirrors: the
/// facade's normal and build edges, dev-only members left out.
pub(super) fn verification_closure() -> Vec<Package> {
    let workspace = facade_workspace();
    let members: Vec<Package> = facade_publish_members(&workspace)
        .into_iter()
        .filter(|package| package.dir != FACADE_DIR)
        .cloned()
        .collect();
    let names: Vec<&str> = members.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "relate-core",
            "relate-executor",
            "relate-markdown",
            "relate-model",
        ]
    );
    members
}

/// The artifacts a green build produces for `closure`, plus the
/// extracted facade's own. Every member's workspace manifest is derived
/// from its directory; relate-model's path is the one entry a caller
/// varies (workspace or registry cache).
pub(super) fn verification_evidence(
    closure: &[Package],
    relate_model_manifest: &str,
) -> BuildEvidence {
    let mut artifact_manifests: Vec<PathBuf> = closure
        .iter()
        .map(|package| {
            if package.name == "relate-model" {
                PathBuf::from(relate_model_manifest)
            } else {
                Path::new("/ws").join(&package.dir).join("Cargo.toml")
            }
        })
        .collect();
    artifact_manifests.push("/tmp/pkg/relate-1.0.0/Cargo.toml".into());
    BuildEvidence {
        artifact_manifests,
        examples: 24,
    }
}
