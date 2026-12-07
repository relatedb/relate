//! The markdown codec's shared refusal vocabulary (ADR-0804 decision
//! 5): the constructor whose refusal text more than one pass shares —
//! the excluded-write-target tail, stated once, never a hand-copied
//! spelling. The key-choice refusals' own vocabulary (the remedy
//! suffix and its constructor) lives with the label-key machinery
//! that raises them (`label_keys.rs`, ADR-0806). Extracted from
//! `checkpoint.rs` (the no-1k-line rule, LABS-311).

use relate_core::Error;
use relate_markdown as md;

/// The one constructor of the excluded-write-target refusals (ADR-0804
/// decision 5): `lead` is the refusal's own lead — the planned node's
/// id, label and path, or the view's — and `remedy` the caller's own
/// act (a node can move; a view cannot); the shared middle and the
/// file that owns the list are stated once here, never per message.
pub(super) fn excluded_target_refusal(lead: impl std::fmt::Display, remedy: &str) -> Error {
    md::vault_error(format!(
        "{lead}, which the markdown.exclude list keeps out of the vault \
         walk; {remedy} the list in {}",
        relate_core::STORE_CONFIG_FILE
    ))
}
