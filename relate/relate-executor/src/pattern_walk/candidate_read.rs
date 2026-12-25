//! The candidate-node read view shared by both walk engines
//! (`exec::candidates::node_ok`, `exec::batch::LazyNodeProps`, and
//! `pattern_walk::pattern_node_ok`): one carrier for a candidate's
//! tombstone-vs-store source, visibility, label-expression admission, and
//! property-map admission.

use std::collections::BTreeMap;

use relate_core::{Node, NodeId, Result, Value};
use relate_ir::NodePattern;
use relate_names::{NamedToken, PropKeyId, SmallName, Token};

use crate::eval::{label_expr_matches, LabelView};
use crate::overlay::ExecGraph;
use crate::props::props_all_eq;
use crate::row::Row;

use super::admit::pattern_match_props;

#[derive(Clone, Copy)]
enum CandidateSource<'a> {
    Tombstone(&'a Node),
    Store,
}

/// A bound candidate node's read view — owning `(graph, id, np, row)`
/// alongside its tombstone-vs-store source so both walk engines
/// (`exec::candidates::node_ok`, `exec::batch::LazyNodeProps`, and
/// `pattern_walk::pattern_node_ok`) state a candidate's context once and
/// share visibility, label-expression, and property admission without
/// re-spelling the fork.
#[derive(Clone, Copy)]
pub(crate) struct NodeReadView<'a> {
    graph: &'a ExecGraph<'a>,
    id: NodeId,
    np: &'a NodePattern,
    row: &'a Row,
    source: CandidateSource<'a>,
}

impl<'a> NodeReadView<'a> {
    fn with_source(
        graph: &'a ExecGraph<'a>,
        id: NodeId,
        np: &'a NodePattern,
        row: &'a Row,
        source: CandidateSource<'a>,
    ) -> Self {
        Self {
            graph,
            id,
            np,
            row,
            source,
        }
    }

    /// View one candidate with Cypher's deleted-but-bound tombstone rule:
    /// when `row` already binds `np.variable` to a node a DELETE removed,
    /// reads serve that binding's tombstone (`refresh_rows` writes the same
    /// id with empty labels and properties) instead of the store, so
    /// `MATCH (u) DELETE u WITH u MATCH (u)` still matches while a labelled
    /// re-match or an unbound variable matches nothing.
    pub(crate) fn for_candidate(
        graph: &'a ExecGraph<'a>,
        id: NodeId,
        np: &'a NodePattern,
        row: &'a Row,
    ) -> Self {
        let source = match np.variable.as_ref().and_then(|v| row.get_name(v)) {
            Some(Value::Node(n)) if n.id == id && graph.is_deleted_node(id) => {
                CandidateSource::Tombstone(n)
            }
            _ => CandidateSource::Store,
        };
        Self::with_source(graph, id, np, row, source)
    }

    /// Store-only candidate view (no deleted-binding tombstone lookup),
    /// used by `pattern_node_ok` for expression pattern walks and
    /// shortest paths.
    pub(crate) fn store(
        graph: &'a ExecGraph<'a>,
        id: NodeId,
        np: &'a NodePattern,
        row: &'a Row,
    ) -> Self {
        Self::with_source(graph, id, np, row, CandidateSource::Store)
    }

    /// Full candidate admission through this view: visibility and label
    /// expression first, then the inline property map against the same
    /// view, propagating any evaluation error. Shared by both walk engines
    /// (`exec::candidates::node_ok` and `pattern_walk::pattern_node_ok`).
    pub(crate) fn admits(&self, params: &BTreeMap<String, Value>) -> Result<bool> {
        if !self.labels_ok(params)? {
            return Ok(false);
        }
        let want = pattern_match_props(
            self.graph,
            self.row,
            self.np.properties.as_ref(),
            &self.np.prop_keys,
            params,
        )?;
        self.props_ok(&want)
    }

    /// Visibility and label-expression admission through this view —
    /// one visibility read per path, and by-name label checks without
    /// materializing the label list when [`NodePattern::labels_serve_by_name`]
    /// holds.
    pub(crate) fn labels_ok(&self, params: &BTreeMap<String, Value>) -> Result<bool> {
        match &self.np.label_expr {
            Some(_) if self.np.labels_serve_by_name() => Ok(self
                .np
                .labels
                .iter()
                .all(|(want, token)| self.has_label(want, *token))),
            Some(expr) => {
                let Some(labels) = self.labels() else {
                    return Ok(false);
                };
                label_expr_matches(self.graph, self.row, params, expr, LabelView::Node(&labels))
            }
            None => Ok(self.visible()),
        }
    }

    /// Property-map admission against pre-evaluated wanted entries through
    /// this view: every entry must be present and `eq_non_null` to its
    /// wanted value.
    pub(crate) fn props_ok(&self, want: &[(NamedToken<PropKeyId>, Value)]) -> Result<bool> {
        props_all_eq(want, |key, value| self.prop_eq(key, value))
    }

    /// One label check: the tombstone's own string list, or the
    /// interning check — whose `None` (an invisible node) fails the
    /// check exactly like an absent label.
    fn has_label(&self, want: &SmallName, token: Token<relate_names::LabelId>) -> bool {
        match self.source {
            CandidateSource::Tombstone(node) => {
                node.labels().iter().any(|have| want == have.as_str())
            }
            // Plan-resolved ids skip the lookup; an unresolved plan keeps the
            // string check. A name the store had not interned at planning
            // fails without a store read unless a write overlay may carry
            // it (its labels stay strings until commit).
            CandidateSource::Store => {
                let seen = want.with_str(|text| match token {
                    Token::Id(tid) => self.graph.node_has_label_id(self.id, tid, text),
                    Token::Unresolved => self.graph.node_has_label(self.id, text),
                    Token::Absent => self.graph.node_has_uninterned_label(self.id, text),
                });
                seen == Some(true)
            }
        }
    }

    /// The whole label list a dynamic expression matches against: the
    /// tombstone's own, or the store's — whose `None` (an invisible
    /// node) the caller reads as "matches nothing".
    fn labels(&self) -> Option<Vec<String>> {
        match self.source {
            CandidateSource::Tombstone(node) => Some(node.labels().to_vec()),
            CandidateSource::Store => self.graph.node_labels(self.id),
        }
    }

    /// Bare visibility: a bound tombstone stays addressable; a store
    /// candidate must exist.
    fn visible(&self) -> bool {
        match self.source {
            CandidateSource::Tombstone(_) => true,
            CandidateSource::Store => self.graph.node_exists(self.id),
        }
    }

    /// Whether the candidate's `key` is `eq_non_null` to `want`: the
    /// tombstone's own map, or the store's in-place read.
    fn prop_eq(&self, key: &NamedToken<PropKeyId>, want: &Value) -> Result<bool> {
        match self.source {
            CandidateSource::Tombstone(node) => Ok(key
                .0
                .with_str(|text| node.properties().get(text))
                .is_some_and(|stored| stored.eq_non_null(want))),
            CandidateSource::Store => self.graph.node_prop_eq(self.id, key, want),
        }
    }
}
