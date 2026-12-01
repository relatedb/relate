//! The spec-version policy's one home (ADR-0744): the released-version
//! vocabulary, the canonical-URI constants, the support sentence both
//! spec-version refusals share, and the gate every document path
//! consults before structure. The typed refusals live in
//! [`crate::error`]; the structural walk in [`crate::validate`]; neither
//! carries version vocabulary of its own.

use crate::value::Value;

/// The one spelling of the latest supported Ontology Graph Spec
/// version. The constants below derive from it, so the accepted
/// ceiling and the URI the error messages name cannot drift apart
/// (ADR-0487 §1).
macro_rules! spec_version {
    () => {
        "1.1.0"
    };
}

/// The one spelling of the base of every canonical spec URI: the
/// released spec version is always the path segment before
/// `schema.json`.
macro_rules! schema_base {
    () => {
        "https://neo4j.com/docs/ontology-graph-spec/"
    };
}

/// The one spelling of the schema file name that ends every canonical
/// spec URI — the segment the gate's tolerance may drop.
macro_rules! schema_file {
    () => {
        "/schema.json"
    };
}

/// The base of every canonical Ontology Graph Spec URI.
pub(crate) const SCHEMA_BASE: &str = schema_base!();

/// Every released Ontology Graph Spec version the gate accepts, oldest
/// first, ending with the latest — the ceiling
/// [`MAX_SUPPORTED_SPEC_VERSION`] names. The gate accepts the canonical
/// URI of each; an accepted older version is re-stamped to the latest
/// in the canonical form. A later released version joins this list with
/// the pin bump — its own ADR, per ADR-0487's closing note.
pub(crate) const RELEASED_SPEC_VERSIONS: &[&str] = &["1.0.0", spec_version!()];

/// The canonical URI of the latest released Ontology Graph Spec: the
/// `$id` of the published `release-spec/v1.1.0` tag, the newest URI the
/// gate accepts, and the URI the canonical form re-stamps every
/// accepted document to.
pub const PINNED_SCHEMA_URI: &str = concat!(schema_base!(), spec_version!(), schema_file!());

/// The highest Ontology Graph Spec version this crate supports.
pub const MAX_SUPPORTED_SPEC_VERSION: &str = spec_version!();

/// The support sentence both spec-version refusals end with — the one
/// composition of [`MAX_SUPPORTED_SPEC_VERSION`] and
/// [`PINNED_SCHEMA_URI`], so the two gates' messages cannot drift.
pub(crate) fn spec_version_support() -> String {
    format!(
        "This version of Relate supports up to Ontology Graph Spec \
         {MAX_SUPPORTED_SPEC_VERSION} ('{PINNED_SCHEMA_URI}')."
    )
}

/// The spec-version gate's one detection (ADR-0487 §1, widened to the
/// released set): the refusal of a root object's `schema` member that
/// is not the canonical URI of a released Ontology Graph Spec version —
/// `Err` carries the submitted URI for the caller's envelope. The URI
/// is read the way the published spec library reads it — surrounding
/// whitespace, trailing slashes and a missing `schema.json` are
/// normalized away, and what remains must be [`SCHEMA_BASE`] plus a
/// released version ([`RELEASED_SPEC_VERSIONS`]) — so the retired
/// 1.0.0 main URI is accepted while its draft line, an unreleased
/// version, a prerelease suffix and another host are not. `Ok` for
/// every accepted spelling, and for every other shape (an absent or
/// non-string `schema` is the structural walk's to report). Both
/// document paths consult this before structure, each attaching its own
/// refusal envelope through one `map_err` expression: the typed parse
/// ([`OntologyError::UnsupportedSpecVersion`](crate::OntologyError::UnsupportedSpecVersion)),
/// the canonicalize path
/// ([`OntologyError::UnsupportedGraphSpecVersion`](crate::OntologyError::UnsupportedGraphSpecVersion)).
pub(crate) fn schema_uri_mismatch(root: &Value) -> Result<(), String> {
    // An absent or non-string `schema` is not a URI at all — the
    // structural walk's to report — so the gate accepts the shape.
    let Some(uri) = root
        .as_object()
        .and_then(|object| object.get("schema"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    // The URI's base form — whitespace, trailing slashes and the schema
    // file name (with its separator, so a glued spelling such as
    // `1.1.0schema.json` is not a tolerant form) normalized away — then
    // the base stripped once, leaving the version segment the released
    // list holds. Both refusals share the one answer — the submitted
    // URI, for the caller's envelope — whether the base is not the
    // canonical one or the version segment is outside the released set.
    let base = uri.trim().trim_end_matches('/');
    let base = base.strip_suffix(schema_file!()).unwrap_or(base);
    let accepted = base
        .trim_end_matches('/')
        .strip_prefix(SCHEMA_BASE)
        .is_some_and(|version| RELEASED_SPEC_VERSIONS.contains(&version));
    if accepted {
        Ok(())
    } else {
        Err(uri.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The released list ends at the ceiling the support sentence and
    /// the `ontology.supported.version` capability row name — an
    /// invariant the two error messages and the listing depend on, so
    /// it is asserted rather than assumed.
    #[test]
    fn the_released_list_ends_at_the_supported_ceiling() {
        assert_eq!(
            RELEASED_SPEC_VERSIONS.last().copied(),
            Some(MAX_SUPPORTED_SPEC_VERSION)
        );
    }
}
