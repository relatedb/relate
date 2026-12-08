//! Explicit snapshot expiration for the Iceberg codec (ADR-0829).
//!
//! Expiration is a helper a maintainer calls, never a timer and never part of
//! a checkpoint: a checkpoint keeps every snapshot until this runs. Per table,
//! it keeps the newest `keep_last` snapshots and the snapshot the envelope
//! names, publishes the table one metadata version newer without the others,
//! and removes each file in the table's `data/` and `metadata/` directories
//! that no retained snapshot reaches.
//!
//! It must not run while a checkpoint is in flight. The store's writer lease
//! serializes the two, so a caller holds it for the whole expiration.

use std::collections::HashSet;

use relate_core::{Error, Result};

use super::{hint_file, metadata, read_prior, snapshot_files, version_file, TABLE_DIRS};
use crate::snapshot::put_object;
use crate::StoreTarget;

/// Expire every table's snapshots but the newest `keep_last` and the one the
/// envelope names. A store with no checkpoint has nothing to expire.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn expire_snapshots(target: &StoreTarget, keep_last: usize) -> Result<()> {
    if keep_last == 0 {
        return Err(Error::storage(
            "expire_snapshots must keep at least one snapshot",
        ));
    }
    let Some((manifest, _)) = super::super::read_codec_manifest(target)? else {
        return Ok(());
    };
    let pinned = manifest.envelope.checkpoint_lsn;
    for dir in TABLE_DIRS {
        expire_table(target, dir, keep_last, pinned)?;
    }
    Ok(())
}

fn expire_table(target: &StoreTarget, dir: &str, keep_last: usize, pinned: u64) -> Result<()> {
    let Some(prior) = read_prior(target, dir)? else {
        return Ok(());
    };
    let (kept, dropped) = metadata::retain_last(&prior.doc, keep_last, Some(pinned))?;
    if dropped == 0 {
        return Ok(());
    }
    let version = prior
        .version
        .checked_add(1)
        .ok_or_else(|| Error::storage("iceberg metadata versions are exhausted"))?;
    let document = serde_json::to_vec(&kept).map_err(|e| Error::storage(e.to_string()))?;
    let current = version_file(dir, version);
    put_object(target, &current, &document)?;
    let hint = hint_file(dir);
    put_object(target, &hint, version.to_string().as_bytes())?;

    // Everything a retained snapshot reaches stays. The new version and the
    // hint stay too; every other file in the table's two directories was
    // reachable only through a dropped snapshot or an older version.
    let mut live: HashSet<String> = HashSet::new();
    live.insert(current);
    live.insert(hint);
    for snapshot in metadata::snapshots(&kept)? {
        let snapshot = metadata::snapshot_ref(snapshot)?;
        let (manifest_path, files) = snapshot_files(target, dir, &snapshot)?;
        live.insert(snapshot.manifest_list);
        live.insert(manifest_path);
        live.extend(files.into_iter().map(|file| file.path));
    }

    let mut stale = Vec::new();
    for sub in ["data", "metadata"] {
        for entry in target.vfs.list_dir(&format!("{dir}/{sub}"))? {
            let path = format!("{dir}/{sub}/{entry}");
            if !live.contains(&path) {
                stale.push(path);
            }
        }
    }
    if !stale.is_empty() {
        target.vfs.remove_files(&stale)?;
    }
    Ok(())
}
