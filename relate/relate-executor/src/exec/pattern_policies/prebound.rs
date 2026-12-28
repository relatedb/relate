//! The pre-bound row rules — the two halves of one policy about values a
//! row already binds to names a pattern position demands, each half
//! reading the IR's own payload walk for its position source:
//! [`binds_a_null`] (the null half, REL8-2023 issue 34, over
//! [`relate_ir::any_pattern_payload`]) and [`check_prebound_entities`]
//! (Neo4j 2026's entity-type half, 22N27/22N01, REL8-4008, over
//! [`relate_ir::walk_top_level_pattern_payloads`]) — a wrong-typed value
//! errors, a null matches nothing — the pattern_policies directory's
//! row-rules member. The entity half runs wherever a row reaches a
//! pattern without a clause arm's admission having judged it — the arm
//! and the `EXISTS` probe ahead of every fold, rung and engine, and each
//! engine's own entry (the classic walker's `match_resolved_path`, the
//! fork's GPM arm) for the rows a fused `WITH`-erasure clause, a
//! streamed MatchChain stage or a junction-split join hands a pattern
//! directly.

use relate_core::{bare_type_name, expected_value_type_detail, Error, Result, Value};
use relate_ir::{
    any_pattern_payload, try_for_each_top_level_pattern_payload, PathPattern, PatternPayload,
    RelPattern,
};
use relate_names::SmallName;

use crate::row::Row;

/// Whether the entering row pre-binds a name this pattern binds to `null`
/// — such a row matches nothing, so every rung of the clause answers it
/// alike. A `null` in the row is a *binding* (a failed `OPTIONAL MATCH`, a
/// `WITH null AS x`, a null list element), and no node, relationship or
/// trail is null, so no binding the pattern makes can reconcile with it
/// (REL8-2023 issue 34, where the GPM engine rebound the name instead).
/// The engine's own null placeholders are inserted mid-walk — a
/// later-declared non-local singleton is pre-bound on the walk's own base
/// row, never the entering one (ADR-0335, ADR-0674) — so the row rule
/// cannot see one, and a null placeholder the engine fork's own rows
/// carry passes the entity half below (null is that half's accepted
/// mismatch).
fn binds_a_null(row: &Row, path: &PathPattern) -> bool {
    any_pattern_payload(path, &mut |payload| {
        payload
            .variable()
            .is_some_and(|name| matches!(row.get_name(name), Some(Value::Null)))
    })
}

/// [`binds_a_null`] over every pattern of one clause — the clause-level
/// null admission: a null-bound row matches nothing, so every rung
/// answers it alike (an `OPTIONAL MATCH` pads its null-extended row).
pub(crate) fn binds_a_null_in_any(patterns: &[PathPattern], row: &Row) -> bool {
    patterns.iter().any(|pattern| binds_a_null(row, pattern))
}

/// The entity kind one pattern position demands — the payload that owns
/// the accepted row value and the error tag together, so the node and
/// relationship positions share one spelling of the check.
#[derive(Clone, Copy)]
enum EntityKind {
    Node,
    Relationship,
}

impl EntityKind {
    /// The 22N27 sentence's expected-entity tag.
    fn tag(self) -> &'static str {
        match self {
            EntityKind::Node => "NODE",
            EntityKind::Relationship => "RELATIONSHIP",
        }
    }

    /// The row values the position accepts: its entity, and null (a null
    /// pre-binding is [`binds_a_null`]'s rule, not this one's).
    fn accepts(self, value: &Value) -> bool {
        match self {
            EntityKind::Node => matches!(value, Value::Null | Value::Node(_)),
            EntityKind::Relationship => matches!(value, Value::Null | Value::Relationship(_)),
        }
    }
}

/// Neo4j 2026's runtime entity-type check for a pre-bound pattern
/// variable: a node position whose variable the row already binds to a
/// non-null non-node value raises 22N27 (`Invalid input '<type>' for
/// <var>. Expected to be NODE.`); a fixed-length relationship position
/// the same for `RELATIONSHIP`; a map raises 22N01's "expected … but was
/// of type MAP" sentence. The one exemption policy — a pre-bound value
/// may instead be the LIST a quantified element binds — is spelled once
/// by [`check_prebound_payload`]'s two exempt arms.
pub(crate) fn check_prebound_entities(path: &PathPattern, row: &Row) -> Result<()> {
    try_for_each_top_level_pattern_payload(path, &mut |payload| {
        check_prebound_payload(payload, row)
    })
}

/// One payload of the top-level walk under the check — the entity half's
/// whole position vocabulary, the list exemption's two arms adjacent: a
/// variable-length rel position may be pre-bound a relationship list
/// (the exact-trail reconciliation), and a quantified group binds
/// list-valued names itself, so neither contributes an entity position.
fn check_prebound_payload(payload: PatternPayload<'_>, row: &Row) -> Result<()> {
    match payload {
        PatternPayload::Node(node) => check_prebound(node.variable.as_ref(), EntityKind::Node, row),
        PatternPayload::Relationship(rel) => check_prebound_fixed_rel(rel, row),
        PatternPayload::Quantified(_) => Ok(()),
    }
}

/// [`check_prebound_entities`] over every pattern of one clause — the
/// clause-level half of [`admit`] and [`check_entering_prebound`].
fn check_prebound_entities_in_any(patterns: &[PathPattern], row: &Row) -> Result<()> {
    for pattern in patterns {
        check_prebound_entities(pattern, row)?;
    }
    Ok(())
}

/// Both halves over one clause and row — the probe's single admission: a
/// null-bound name answers `Ok(false)` (the row matches nothing), a
/// wrong-typed value errors, anything else admits.
pub(crate) fn admit(patterns: &[PathPattern], row: &Row) -> Result<bool> {
    if binds_a_null_in_any(patterns, row) {
        return Ok(false);
    }
    check_prebound_entities_in_any(patterns, row)?;
    Ok(true)
}

/// [`check_prebound_entities`] over every entering row of one clause —
/// the `MATCH` arm's own preamble spelling, so the arm's entering-rows
/// block reads one named admission.
pub(crate) fn check_entering_prebound(patterns: &[PathPattern], rows: &[Row]) -> Result<()> {
    for row in rows {
        check_prebound_entities_in_any(patterns, row)?;
    }
    Ok(())
}

/// One relationship position under the var-length carve-out: a
/// variable-length rel variable may be pre-bound a relationship list
/// (the exact-trail reconciliation), so it is exempt; a fixed-length
/// position takes the check.
fn check_prebound_fixed_rel(rel: &RelPattern, row: &Row) -> Result<()> {
    if rel.quantification.is_var_length() {
        return Ok(());
    }
    check_prebound(rel.variable.as_ref(), EntityKind::Relationship, row)
}

/// The one position check: a name the row does not bind is the pattern's
/// to bind; a bound value the position accepts reconciles; anything else
/// is the 22N27/22N01 error. Row reads bridge through the allocation-free
/// text read.
fn check_prebound(variable: Option<&SmallName>, kind: EntityKind, row: &Row) -> Result<()> {
    let Some(variable) = variable else {
        return Ok(());
    };
    let Some(value) = row.get_name(variable) else {
        return Ok(());
    };
    if !kind.accepts(value) {
        return Err(variable.with_str(|text| entity_type_error(text, value, kind)));
    }
    Ok(())
}

/// The 22N27 / 22N01 error for a wrong-typed pre-bound entity: a map gets
/// 22N01's "expected … but was of type MAP" sentence, every other value
/// 22N27's invalid-entity sentence.
fn entity_type_error(variable: &str, value: &Value, kind: EntityKind) -> Error {
    if matches!(value, Value::Map(_)) {
        Error::invalid_argument_type(expected_value_type_detail(kind.tag(), value))
    } else {
        Error::invalid_argument_type(format!(
            "Invalid input '{}' for {variable}. Expected to be {}.",
            bare_type_name(value),
            kind.tag()
        ))
    }
}
