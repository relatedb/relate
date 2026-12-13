//! The `||` concatenation operator's one policy home (ADR-0919): the
//! operand rows (which left kind narrows the right to what), the pair
//! rule over them, and the runtime pair classification. Every layer
//! reads this module and none restates a row — relate-front's scoped
//! operand rule renders the reference's sentences from the pair
//! verdict, the planner's plan-cache hit veto mirrors the verdict over
//! its pin model, and the executor's evaluator reads the runtime
//! classification for the dynamic shapes — so the cold rule, the
//! hit veto and the runtime answer cannot drift apart. The module
//! sits beside [`crate::static_input_table`] (an operator's rows beside
//! the kinds they admit) and borrows [`StaticArgKind`]'s vocabulary
//! and [`StaticArgKind::admitted_by`] membership.

use crate::static_input_types::StaticArgKind;
use crate::typename::value_type_name;
use crate::Value;

/// One `||` operand row (ADR-0919): the left kind that narrows the
/// right to it (`None` for the property value domain's row, the one
/// left that is no kind) and the right-operand kinds the row accepts —
/// both columns of the row model in one table, so the left triggers
/// [`ConcatRow::of_left`] covers and the accepts membership the rows
/// admit cannot drift apart.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConcatRow {
    /// The left kind that narrows the right to this row.
    left: Option<StaticArgKind>,
    /// The row's accepted right-operand kinds — the one accepts table
    /// every membership question reads through
    /// [`StaticArgKind::admitted_by`] (a list matches by class, the
    /// element decoration never gates), and the sentence renderers
    /// compose their expected-set spellings from (the members' UPPER
    /// names), so a row change is a slice edit that moves the sentence
    /// with it.
    accepts: &'static [StaticArgKind],
}

impl ConcatRow {
    /// The row beside a null left (null rescues only a pairing whose
    /// other side the operator admits, so it narrows nothing) and the
    /// set an off-signature left is rejected against.
    pub(crate) const SIGNATURE: Self = Self {
        left: Some(StaticArgKind::Null),
        accepts: &[
            StaticArgKind::Path,
            StaticArgKind::String,
            StaticArgKind::List(None),
        ],
    };
    /// A path left wants a path.
    pub(crate) const PATH: Self = Self {
        left: Some(StaticArgKind::Path),
        accepts: &[StaticArgKind::Path],
    };
    /// A string left wants a string.
    pub(crate) const STRING: Self = Self {
        left: Some(StaticArgKind::String),
        accepts: &[StaticArgKind::String],
    };
    /// A list left wants a list.
    pub(crate) const LIST: Self = Self {
        left: Some(StaticArgKind::List(None)),
        accepts: &[StaticArgKind::List(None)],
    };
    /// A property read left — statically the property value domain,
    /// never a path or an entity — wants the domain's concat members;
    /// its left is no kind, which is why no `of_left` lookup finds it.
    pub(crate) const PROPERTY_VALUES: Self = Self {
        left: None,
        accepts: &[StaticArgKind::String, StaticArgKind::List(None)],
    };
    /// Every row, in the order the pair rule's left fold consults.
    const ALL: [Self; 5] = [
        Self::SIGNATURE,
        Self::PATH,
        Self::STRING,
        Self::LIST,
        Self::PROPERTY_VALUES,
    ];

    /// The row's accepted right-operand kinds.
    pub fn accepts(&self) -> &'static [StaticArgKind] {
        self.accepts
    }

    /// The row a decided left kind narrows the right to — derived from
    /// the row table, never a second vocabulary: the row whose left
    /// trigger admits the kind by class (a list matches any list), the
    /// membership rule [`StaticArgKind::admitted_by`] owns. `None` for
    /// a kind no row's trigger covers (the caller rejects the left
    /// against [`ConcatRow::SIGNATURE`]'s members).
    /// `pub(crate)`: the pair rule (this module) is the one consultee;
    /// the sibling crates reach the rows through the verdict it returns.
    pub(crate) fn of_left(left: &StaticArgKind) -> Option<Self> {
        Self::ALL.into_iter().find(|row| {
            row.left
                .as_ref()
                .is_some_and(|trigger| left.admitted_by(std::slice::from_ref(trigger)))
        })
    }

    /// Whether `right` satisfies the row — the accepts membership
    /// through [`StaticArgKind::admitted_by`], with a null right
    /// rescuing every row (null is the operator's own propagation).
    pub(crate) fn admits(&self, right: &StaticArgKind) -> bool {
        matches!(right, StaticArgKind::Null) || right.admitted_by(self.accepts)
    }

    /// Whether the property value domain satisfies the row — derived
    /// from the one row table, never a second statement of the
    /// property row's members: exactly where the row admits one of
    /// [`ConcatRow::PROPERTY_VALUES`]'s accepted kinds.
    pub(crate) fn admits_property(&self) -> bool {
        ConcatRow::PROPERTY_VALUES
            .accepts()
            .iter()
            .any(|kind| self.admits(kind))
    }
}

/// One `||` operand as the pair rule classifies it — the one shape both
/// layers resolve to: relate-front's scoped rule (one decided kind per
/// side, its parameter provenance carried beside it for the sentence)
/// and the planner's plan-cache hit veto (every decided kind the pin
/// model holds — a candidate set whose rejecting member is the safe
/// direction).
#[derive(Debug)]
pub enum ConcatOperand {
    /// The operand's decided kind candidates; a null kind is decided
    /// (it rescues).
    Decided(Vec<StaticArgKind>),
    /// A property read on an entity base: the property value domain —
    /// any value a property can hold, never a path or an entity.
    Property,
    /// No rule: the evaluator answers per row.
    Undecided,
}

/// Which side of a rejected `||` pair the mismatch names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConcatSide {
    /// A decided left kind outside the signature names the left.
    Left,
    /// Every other mismatch names the right.
    Right,
}

/// One `||` pair's verdict — the pair rule both layers read.
#[derive(Debug)]
pub enum ConcatPair {
    /// The operator answers the pair: a concatenation, a join or a
    /// null propagation.
    Admits,
    /// The mismatch: the row the non-offending side narrows the right
    /// to (the full signature when a decided left sits outside it), and
    /// the side the sentence names.
    Rejects { row: ConcatRow, side: ConcatSide },
}

/// The one `||` pair rule: the left first — an undecided left carries
/// no rule, a property left narrows the right to the property domain's
/// concat members, and a decided left narrows the right to its own row
/// (a kind outside the signature rejecting the left against the full
/// signature whatever the right is); then the right against the rows —
/// the first row that refuses a decided candidate, or that no row's
/// accepts set can hold a property read, names the right. A null
/// rescues — a null right against every row, a null left by narrowing
/// to the full signature — unless an off-signature decided left rejects
/// first, whatever the right is; an undecided right never flips a
/// verdict. A multi-candidate side rejects on any member — the safe
/// direction for the pin model's name-scoped candidates.
pub fn concat_pair(left: &ConcatOperand, right: &ConcatOperand) -> ConcatPair {
    // The left's rows — each candidate kind's narrowing, `None` for a
    // kind outside the signature.
    let rows = match left {
        ConcatOperand::Undecided => return ConcatPair::Admits,
        ConcatOperand::Property => vec![ConcatRow::PROPERTY_VALUES],
        ConcatOperand::Decided(kinds) => {
            // The fold states the off-signature rule once: a candidate
            // kind outside the signature collapses the collection to
            // None, and the left is rejected against the full signature
            // whatever the right is.
            match kinds
                .iter()
                .map(ConcatRow::of_left)
                .collect::<Option<Vec<_>>>()
            {
                Some(rows) => rows,
                None => {
                    return ConcatPair::Rejects {
                        row: ConcatRow::SIGNATURE,
                        side: ConcatSide::Left,
                    }
                }
            }
        }
    };
    // The one refusal — the first row that refuses the right (the
    // single-candidate front side has exactly one).
    let refused = match right {
        // An empty candidate set is unrepresentable — no constructor
        // builds one (the front's side is a single kind, the mirror's
        // folds only from non-empty candidate sets) — and refuses
        // rather than silently admitting.
        ConcatOperand::Decided(rights) if rights.is_empty() => {
            return ConcatPair::Rejects {
                row: ConcatRow::SIGNATURE,
                side: ConcatSide::Right,
            }
        }
        ConcatOperand::Decided(rights) => rows
            .iter()
            .find(|row| rights.iter().any(|kind| !row.admits(kind))),
        ConcatOperand::Property => rows.iter().find(|row| !row.admits_property()),
        ConcatOperand::Undecided => None,
    };
    match refused {
        Some(row) => ConcatPair::Rejects {
            row: row.clone(),
            side: ConcatSide::Right,
        },
        None => ConcatPair::Admits,
    }
}

/// The signature row's members in the reference's runtime sentence
/// order — the same three kinds [`ConcatRow::SIGNATURE`] accepts (pinned
/// by test below, so the membership cannot drift), its runtime rows
/// leading with the string where its compile-time rows (the composed row
/// spelling the front renders) lead with the path; each layer keeps the
/// order its pins record.
const RUNTIME_SIGNATURE_MEMBERS: [StaticArgKind; 3] = [
    StaticArgKind::String,
    StaticArgKind::List(None),
    StaticArgKind::Path,
];
/// The full signature as the runtime sentence spells it —
/// [`RUNTIME_SIGNATURE_MEMBERS`]' UPPER names through the one join,
/// composed per mismatch (the cold path), so the spelling derives from
/// the members and never restates them.
fn runtime_signature() -> String {
    crate::typename::sentence_disjunction(
        RUNTIME_SIGNATURE_MEMBERS[0].wire_name(),
        RUNTIME_SIGNATURE_MEMBERS[1..]
            .iter()
            .map(|kind| kind.wire_name()),
    )
}

/// The `||` operator's value-level signature — the kind-level rows' one
/// spelling: the parameter typing's kind projection filtered by the
/// signature row's membership. The projection drops a list's element
/// decoration, so the runtime names the kind (`LIST`, not the
/// decorated value type); a byte array projects to no kind, an
/// explicit exclusion.
fn admitted_kind(value: &Value) -> Option<StaticArgKind> {
    StaticArgKind::of_param_value(value).filter(|kind| ConcatRow::SIGNATURE.admits(kind))
}

/// The `||` pair's runtime classification — the shapes no pairing arm
/// and no static rule decided (ADR-0919): null propagation beside an
/// operand the operator admits, or the shared 22N01 expected/actual
/// mismatch with its expected set and offending operand composed once
/// for the evaluator.
#[derive(Debug)]
pub enum ConcatRuntime {
    /// A null beside an operand the operator admits, or another null:
    /// the answer is null.
    Null,
    /// The mismatch: the expected set the left decides — its own kind
    /// (`PATH NOT NULL`, the reference's runtime spelling), or the full
    /// signature for a left the operator does not admit — and the named
    /// operand's type name (that left, the right for every other
    /// shape).
    Mismatch { expected: String, actual: String },
}

/// The one runtime classification: a null beside an admitted operand
/// (or another null) propagates; beside any other operand the mismatch
/// names that operand against the full signature (null rescues only a
/// valid pairing), and with no null in the pair an admitted left names
/// the right against its own kind while an off-signature left names
/// itself against the signature.
pub fn concat_runtime_pair(l: &Value, r: &Value) -> ConcatRuntime {
    let mismatch = |expected: String, offender: &Value| ConcatRuntime::Mismatch {
        expected,
        actual: value_type_name(offender),
    };
    // A null beside an operand the operator admits propagates — null
    // included, the signature row's own rescue; beside any other
    // operand the mismatch names that operand against the full
    // signature (null rescues only a valid pairing).
    let null_beside = |other: &Value| match admitted_kind(other) {
        Some(_) => ConcatRuntime::Null,
        None => mismatch(runtime_signature(), other),
    };
    if matches!(l, Value::Null) {
        return null_beside(r);
    }
    if matches!(r, Value::Null) {
        return null_beside(l);
    }
    match admitted_kind(l) {
        Some(kind) => mismatch(crate::typename::suffixed(&kind.wire_name()), r),
        None => mismatch(runtime_signature(), l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temporal::TemporalKind;

    /// `of_left`'s covered kinds are exactly the row table's non-null
    /// left triggers, matched by class (a list trigger covers every
    /// list decoration); the property row's `None` trigger covers none,
    /// and every off-signature kind answers `None`.
    #[test]
    fn of_left_covers_exactly_the_row_triggers() {
        for row in ConcatRow::ALL {
            match row.left.as_ref() {
                Some(trigger) => {
                    assert_eq!(
                        ConcatRow::of_left(trigger),
                        Some(row.clone()),
                        "{trigger:?}"
                    );
                    // A list trigger covers any element decoration.
                    if matches!(trigger, StaticArgKind::List(None)) {
                        assert_eq!(
                            ConcatRow::of_left(&StaticArgKind::List(Some(Box::new(
                                StaticArgKind::Integer
                            )))),
                            Some(row)
                        );
                    }
                }
                None => assert_eq!(row, ConcatRow::PROPERTY_VALUES),
            }
        }
        for off in [
            StaticArgKind::Node,
            StaticArgKind::Integer,
            StaticArgKind::Map,
            StaticArgKind::Temporal(TemporalKind::Date),
        ] {
            assert_eq!(ConcatRow::of_left(&off), None, "{off:?}");
        }
    }

    /// The property-domain row admits a property read exactly where its
    /// accepts set holds a string or a list — derived from the row
    /// table, never a second statement of the property row's members.
    #[test]
    fn admits_property_follows_the_property_row() {
        assert!(ConcatRow::SIGNATURE.admits_property());
        assert!(!ConcatRow::PATH.admits_property());
        assert!(ConcatRow::STRING.admits_property());
        assert!(ConcatRow::LIST.admits_property());
        assert!(ConcatRow::PROPERTY_VALUES.admits_property());
    }

    /// The runtime signature is the signature row's membership in the
    /// reference's runtime order: the members are exactly the row's
    /// accepts (by class), and the spelling is their UPPER names through
    /// the one join.
    #[test]
    fn runtime_signature_is_the_signature_row() {
        let row = ConcatRow::SIGNATURE.accepts();
        for member in &RUNTIME_SIGNATURE_MEMBERS {
            assert!(
                row.iter()
                    .any(|accepted| member.admitted_by(std::slice::from_ref(accepted))),
                "the runtime member {member:?} is not a signature-row accept"
            );
        }
        assert_eq!(runtime_signature(), "STRING, LIST or PATH");
    }

    /// The runtime classification's expected sets: an admitted left
    /// names its own kind (the undecorated list name, never the
    /// decorated value type), an off-signature or null-beside operand
    /// the full runtime signature.
    #[test]
    fn runtime_pair_names_the_kind_and_the_signature() {
        let path = Value::from_path(crate::Path {
            nodes: vec![],
            rels: vec![],
        });
        assert!(matches!(
            concat_runtime_pair(&Value::List(vec![Value::Int(1)].into()), &Value::Int(1)),
            ConcatRuntime::Mismatch { expected, .. } if expected == "LIST NOT NULL"
        ));
        assert!(matches!(
            concat_runtime_pair(&Value::Bool(true), &path),
            ConcatRuntime::Mismatch { ref expected, .. } if expected == "STRING, LIST or PATH"
        ));
        assert!(matches!(
            concat_runtime_pair(&Value::Null, &Value::Int(1)),
            ConcatRuntime::Mismatch { ref expected, .. } if expected == "STRING, LIST or PATH"
        ));
        assert!(matches!(
            concat_runtime_pair(&Value::String("a".into()), &Value::Null),
            ConcatRuntime::Null
        ));
    }
}
