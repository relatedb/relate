//! Dynamic label/property-key evaluation and label-expression matching.

use std::collections::{BTreeMap, HashSet};

use relate_core::{Error, Result, Value};
use relate_ir::{DynamicLabelQuantifier, Expr, LabelExpr};

use crate::overlay::ExecGraph;
use crate::row::Row;

use super::entity_access::{live_rel_type, read_node_labels};
use super::eval;

pub(crate) fn dynamic_property_key(value: Value) -> Result<String> {
    // The type and token-name rule lives in `relate-core::dynamic`, the
    // one module the front's compile-time fold shares (LABS-709).
    relate_core::dynamic_property_key(&value).map_err(Error::from)
}

pub(crate) fn dynamic_label_names(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    expr: &Expr,
) -> Result<Vec<String>> {
    let value = eval(graph, row, expr, params)?;
    // Same shared rule as `dynamic_property_key` (STRING or LIST<STRING>,
    // non-empty, NUL-free), reused rather than restated.
    relate_core::dynamic_label_names(&value).map_err(Error::from)
}

/// The label set one label expression is matched against — the one
/// typed operand the matcher reads: a node's live labels, or a
/// relationship's single type with its committed-deletion empty form
/// (`None`, the twin of a node's empty set), so the wildcard's answer
/// comes from the variant and no positional flag travels beside the
/// set.
#[derive(Clone, Copy)]
pub(crate) enum LabelView<'a> {
    Node(&'a [String]),
    Relationship(Option<&'a str>),
}

impl LabelView<'_> {
    /// Every label or relationship type this view carries: the node's live
    /// labels, or the relationship's single type (empty on a committed
    /// deletion). Both [`Self::carries`] and [`Self::wildcard`] derive from
    /// this one primitive.
    fn names(&self) -> impl Iterator<Item = &str> {
        let (labels, rel_type) = match *self {
            Self::Node(labels) => (labels, None),
            Self::Relationship(rel_type) => (&[][..], rel_type),
        };
        labels.iter().map(String::as_str).chain(rel_type)
    }

    /// Whether the set carries one label.
    fn carries(&self, name: &str) -> bool {
        self.names().any(|have| have == name)
    }

    /// The wildcard's answer: an operand matches with any label — a
    /// relationship through its ever-present type, a committed deletion
    /// of either kind through the set it no longer carries.
    fn wildcard(&self) -> bool {
        self.names().next().is_some()
    }
}

pub(crate) fn label_expr_matches(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    expr: &LabelExpr,
    view: LabelView<'_>,
) -> Result<bool> {
    Ok(match expr {
        LabelExpr::Label(name) => name.with_str(|name| view.carries(name)),
        LabelExpr::Wildcard => view.wildcard(),
        LabelExpr::Dynamic { expr, quantifier } => {
            let names = dynamic_label_names(graph, row, params, expr)?;
            match quantifier {
                DynamicLabelQuantifier::Any => names.iter().any(|name| view.carries(name)),
                DynamicLabelQuantifier::Default | DynamicLabelQuantifier::All => {
                    names.iter().all(|name| view.carries(name))
                }
            }
        }
        LabelExpr::Not(inner) => !label_expr_matches(graph, row, params, inner, view)?,
        LabelExpr::And(items) => {
            let mut matched = true;
            for item in items {
                if !label_expr_matches(graph, row, params, item, view)? {
                    matched = false;
                    break;
                }
            }
            matched
        }
        LabelExpr::Or(items) => {
            let mut matched = false;
            for item in items {
                if label_expr_matches(graph, row, params, item, view)? {
                    matched = true;
                    break;
                }
            }
            matched
        }
    })
}

/// One label predicate's evaluation — `n:Label`, `IS LABELED`, the
/// dynamic and compound forms: the operand's live label set as one
/// [`LabelView`] (the node half through [`read_node_labels`],
/// `labels()`' own read; the relationship half through
/// [`live_rel_type`], `type()`' own read, a committed deletion carrying
/// none) against the label expression — the one walk, so negation and
/// compound forms derive from the set. `strict` is the strict
/// spellings' typed refusal for a non-entity operand (`x IS A` and
/// friends; the bare non-strict spelling answers `false`).
pub(crate) fn eval_label_predicate(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    expr: &Expr,
    label_expr: &LabelExpr,
    strict: bool,
) -> Result<Value> {
    let v = eval(graph, row, expr, params)?;
    Ok(match &v {
        Value::Node(n) => {
            let labels = read_node_labels(graph, n, "a label predicate")?;
            Value::Bool(label_expr_matches(
                graph,
                row,
                params,
                label_expr,
                LabelView::Node(&labels),
            )?)
        }
        Value::Relationship(r) => {
            let view = LabelView::Relationship(live_rel_type(graph, r));
            Value::Bool(label_expr_matches(graph, row, params, label_expr, view)?)
        }
        Value::Null => Value::Null,
        _ if strict => {
            return Err(Error::invalid_argument_type(
                "IS LABELED requires a node or relationship",
            ))
        }
        _ => Value::Bool(false),
    })
}

/// The two write positions a label list resolves in — a CREATE/MERGE
/// pattern's label expression and a SET/REMOVE label list — owning
/// everything the positions differ by in one table
/// ([`WriteLabelForm::rules`]): whether conjunctions belong to the
/// grammar, and the two authored rejection texts.
#[derive(Clone, Copy)]
pub(crate) enum WriteLabelForm {
    /// A CREATE/MERGE pattern's label expression: conjunctions allowed.
    CreateMerge,
    /// A SET/REMOVE label list: flat atoms by the parser's own contract
    /// (see `SetItem::labels`).
    SetRemove,
}

/// What one [`WriteLabelForm`] decides, read from the one table — the
/// conjunction arm of [`resolve_label_list`]'s walk and the two
/// rejection texts — so the positions can never disagree.
struct WriteLabelRules {
    /// Whether `And` is part of the position's grammar (recursed into)
    /// or an unsupported shape (rejected with `shape_err`).
    conjunctions: bool,
    /// The `$any()` quantifier's rejection text.
    any_err: &'static str,
    /// The unsupported-shape rejection text.
    shape_err: &'static str,
}

impl WriteLabelForm {
    /// The one match over the position vocabulary.
    fn rules(self) -> WriteLabelRules {
        match self {
            WriteLabelForm::CreateMerge => WriteLabelRules {
                conjunctions: true,
                any_err: "InvalidLabelExpression: $any() is not allowed in CREATE/MERGE",
                shape_err: "InvalidLabelExpression: CREATE/MERGE only supports conjunctions",
            },
            WriteLabelForm::SetRemove => WriteLabelRules {
                conjunctions: false,
                any_err: "InvalidLabelExpression: $any() is not allowed in SET/REMOVE",
                shape_err:
                    "InvalidLabelExpression: SET/REMOVE only supports plain or dynamic labels",
            },
        }
    }
}

/// The one label-list resolver every write position shares
/// (stellar F-2-2: the creation and SET/REMOVE halves were two copies of
/// one leaf policy): a static atom pushes its name, a dynamic atom
/// resolves through the shared dynamic-label rule, a conjunction recurses
/// where the position's grammar admits it, and `$any()` plus every
/// unsupported shape fails with the position's authored texts. The
/// collected list dedups in first-occurrence order.
pub(crate) fn resolve_label_list<'a>(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    items: impl IntoIterator<Item = &'a LabelExpr>,
    form: WriteLabelForm,
) -> Result<Vec<String>> {
    let rules = form.rules();
    let mut labels = Vec::new();
    for item in items {
        rules.append(graph, row, params, item, &mut labels)?;
    }
    let mut seen = HashSet::new();
    labels.retain(|label| seen.insert(label.clone()));
    Ok(labels)
}

impl WriteLabelRules {
    /// The leaf walk: one item of one position's list into `out`.
    fn append(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        params: &BTreeMap<String, Value>,
        expr: &LabelExpr,
        out: &mut Vec<String>,
    ) -> Result<()> {
        match expr {
            LabelExpr::Label(name) => out.push(name.to_string()),
            LabelExpr::And(items) if self.conjunctions => {
                for item in items {
                    self.append(graph, row, params, item, out)?;
                }
            }
            LabelExpr::Dynamic { expr, quantifier } => {
                if *quantifier == DynamicLabelQuantifier::Any {
                    // The backstop, not the authority: the front's
                    // battery rejects `$any()` for SET/REMOVE before
                    // lowering (validate_set_remove_label_no_any —
                    // row-independent, live 2026.10 rejects at parse
                    // time), so a lowered write never carries it; this
                    // arm only fails loud if that guarantee is ever
                    // bypassed.
                    return Err(Error::semantic(self.any_err));
                }
                out.extend(dynamic_label_names(graph, row, params, expr)?);
            }
            _ => return Err(Error::semantic(self.shape_err)),
        }
        Ok(())
    }
}

/// A SET/REMOVE label list, resolved through the one shared
/// [`resolve_label_list`] (the flat-atom position: conjunctions are not
/// part of its grammar). The `$any()` arm of the shared walk is the
/// backstop — the front's battery owns the row-independent rule.
pub(crate) fn resolve_write_labels(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    items: &[LabelExpr],
) -> Result<Vec<String>> {
    resolve_label_list(graph, row, params, items, WriteLabelForm::SetRemove)
}
