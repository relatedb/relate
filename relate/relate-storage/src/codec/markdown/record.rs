//! The markdown codec's extension of the sidecar manifest (ADR-0406
//! §2/§5, ADR-0460): the learned schema, the body-property
//! configuration and the embeddings, flattened beside the family's
//! shared core so the on-disk sidecar stays one flat object.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::super::sidecar::{SidecarCodec, SidecarManifest};
use super::MarkdownBodyProperties;

/// The markdown vault's sidecar manifest: the family's shared core plus
/// the markdown record.
pub(super) type VaultManifest = SidecarManifest<MarkdownRecord>;

/// The generated/learned schema (ADR-0406 §2): descriptive, never
/// prescriptive — the vault stays authoritative and drift regenerates
/// it at the next checkpoint.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub(super) struct LearnedSchema {
    /// Label → its key property name (the filename source).
    #[serde(default)]
    pub(super) keys: BTreeMap<String, String>,
    /// The relationship-type vocabulary the frontmatter classification
    /// consults.
    #[serde(default)]
    pub(super) rel_types: BTreeSet<String>,
    /// Files whose vault key was a case-only duplicate and folded to
    /// the first spelling (ADR-0406 §2) — the load's warning record;
    /// the loser file is deleted at the next checkpoint.
    #[serde(default)]
    pub(super) folded_keys: BTreeSet<String>,
}

/// The markdown codec's own sidecar fields.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub(super) struct MarkdownRecord {
    #[serde(default)]
    pub(super) learned: LearnedSchema,
    /// The body-property configuration (ADR-0460): the ordered default
    /// list plus per-label overrides. Store configuration, not learned
    /// schema — recorded at every checkpoint, replaced only by an
    /// explicit open-time config; an omitted field is the legacy
    /// single-property `body` form.
    #[serde(default, skip_serializing_if = "MarkdownBodyProperties::is_default")]
    pub(super) bodies: MarkdownBodyProperties,
    /// Embeddings (vector-indexed properties), keyed `"<vault path>#<property>"`.
    #[serde(default)]
    pub(super) embeddings: BTreeMap<String, serde_json::Value>,
}

/// The markdown vault's bootstrap skeleton — the base a store with no
/// sidecar loads over and re-baselines.
pub(super) fn bootstrap() -> VaultManifest {
    VaultManifest::bootstrap(SidecarCodec::Markdown, MarkdownRecord::default())
}
