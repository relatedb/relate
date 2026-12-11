//! The codec's own unit tests: the body-property grammar, the answer
//! mapping of its pipelines' failures, and the legacy relationship
//! identity.

use super::*;

#[test]
fn body_properties_parse_resolve_and_reject_the_bad() {
    // The one grammar both the flag and the env var use: bare entries
    // accumulate as the default in order; Label= entries override.
    let config = MarkdownBodyProperties::parse("summary,notes;Book=summary,review").unwrap();
    assert_eq!(
        config.default,
        vec!["summary".to_string(), "notes".to_string()]
    );
    assert_eq!(
        config.per_label.get("Book").unwrap(),
        &vec!["summary".to_string(), "review".to_string()]
    );
    // Resolution: the plain per-label-else-default lookup. The legacy
    // `body` form is materialized at the boundaries — parse normalizes
    // a per-label-only spec, and resolve_bodies the sidecar's wire
    // form — never inside resolve.
    assert_eq!(config.resolve("Person"), vec!["summary", "notes"]);
    assert_eq!(config.resolve("Book"), vec!["summary", "review"]);
    let per_label_only = MarkdownBodyProperties::parse("Book=review").unwrap();
    assert_eq!(per_label_only.default, vec!["body".to_string()]);
    assert_eq!(per_label_only.resolve("Book"), vec!["review"]);
    assert_eq!(per_label_only.resolve("Person"), vec!["body"]);
    // The `;`-less single list is the common form.
    assert_eq!(
        MarkdownBodyProperties::parse("summary,notes")
            .unwrap()
            .default,
        vec!["summary".to_string(), "notes".to_string()]
    );
    // Fail-closed grammar: empty entries, empty names, nothing at all,
    // reserved names, duplicate names, and a duplicate label (never
    // silently last-wins).
    for bad in [
        "",
        "  ",
        ";",
        "summary,,notes",
        "summary,",
        "Book=",
        "=notes",
        "Book=,",
        "type,summary",
        "summary,summary",
        "Book=notes,notes",
        "Book=summary;Book=review",
        // '=' is the entry separator; a name carrying one can never be
        // expressed back by the grammar.
        "Book=summary=x",
    ] {
        assert!(
            MarkdownBodyProperties::parse(bad).is_err(),
            "parse accepted {bad:?}"
        );
    }
    // An empty per-label list is refused by validate too — resolve()
    // would return it and the grammar would drop the label's whole
    // body at the next checkpoint.
    let mut empty_list = MarkdownBodyProperties::default();
    empty_list.per_label.insert("Book".to_string(), Vec::new());
    assert!(
        empty_list.validate().is_err(),
        "validate accepted {empty_list:?}"
    );
}

/// Only the pipeline's refusals answer as the codec's, with the kind
/// their site raised; any other engine failure — a storage error
/// included — reaches the host as a failed call, never as a refusal.
#[test]
fn only_pipeline_refusals_answer_as_codec_refusals() {
    for codec_refusal in [CodecError::unsupported("no"), CodecError::malformed("bad")] {
        assert_eq!(
            refusal(Error::codec_refused(md::CODEC_NAME, codec_refusal.clone())),
            FolderCodecError::Codec(codec_refusal)
        );
    }
    for other in [
        Error::storage("bad file"),
        Error::internal("broken invariant"),
        Error::io("disk gone"),
    ] {
        let text = other.to_string();
        assert_eq!(refusal(other), FolderCodecError::Transport(text));
    }
}

/// A relationship whose properties do not encode as JSON has no legacy
/// identity to look up: the codec refuses it as malformed, never
/// answering "no legacy identity" and handing it a fresh id.
#[test]
fn legacy_rel_identities_refuse_properties_that_do_not_encode() {
    let codec = MarkdownCodec::new(None);
    let rel = |value: relate_model::CypherValue| CodecRel {
        rel_type: "KNOWS".to_string(),
        start: "Ada".to_string(),
        end: "Grace".to_string(),
        props: [("weight".to_string(), value)].into_iter().collect(),
    };
    let identities = codec
        .legacy_rel_identities(&[
            rel(relate_model::CypherValue::Float(1.5)),
            rel(relate_model::CypherValue::Float(2.5)),
        ])
        .unwrap();
    assert_eq!(identities.len(), 2);
    assert!(identities.iter().all(|identity| identity
        .as_ref()
        .is_some_and(|identity| identity.starts_with("Ada\u{1}KNOWS\u{1}Grace"))));
    let err = codec
        .legacy_rel_identities(&[
            rel(relate_model::CypherValue::Float(1.5)),
            rel(relate_model::CypherValue::Float(f64::NAN)),
        ])
        .unwrap_err();
    assert!(
        matches!(&err, FolderCodecError::Codec(refusal)
            if refusal.kind == relate_model::folder_codec::CodecErrorKind::Malformed
                && refusal.message.contains("relationship 'KNOWS' from 'Ada' to 'Grace'")),
        "{err:?}"
    );
}
