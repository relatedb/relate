//! Which start-node `WHERE` conjuncts the 0-hop batch chain compiles into
//! per-candidate predicates, versus which the candidate stream it drives from
//! the same conjuncts already answers exactly (ADR-0734).
//!
//! An `id(v)` / `elementId(v)` / bare-node predicate has no `NodeBytecode`
//! arm, so compiling it as a per-candidate predicate declines [`super::compile`]
//! and the whole batch lane. A zero-hop aggregate over such a predicate
//! (`MATCH (n) WHERE id(n) IN [...] RETURN count(n.key)`, the A/B harness's
//! `batch_in_*` / `batch_range` probes) then falls back to the interpreter,
//! which reads `n.key` one row at a time through `PropStore::point` — one
//! row-group decode per id instead of one per touched group. The stream answers
//! these predicates exactly, so the batch chain drops them from the compiled
//! predicates and lets the stream apply them.

use std::borrow::Cow;
use std::collections::BTreeMap;

use relate_core::Value;
use relate_ir::{Expr, NodePattern};

use crate::overlay::ExecGraph;
use crate::pattern_walk::{extract_id_bounds, leaf_seek, Seek};
use crate::row::Row;

/// The conjuncts [`super::compile`] must turn into per-candidate predicates:
/// every conjunct EXCEPT the `id(v)` predicates the candidate stream already
/// applies exactly.
///
/// - An id seek (`id(v) =/IN …`, `elementId(v) =/IN …`, `v IN [nodes…]`) is
///   [`Seek::Ids`] — exact and highest-ranked, so it always serves the stream;
///   the conjunct is already applied and is dropped.
/// - With no seek at all over a node whose labels a name lookup bounds, the
///   funnel applies the `id(v)` inequalities exactly on every candidate path
///   it can take: `CandidateStream::IdRange` when no index answers, and the
///   OR-union serve's ids bounded by the same range when one does.
///
/// Any other conjunct is kept: a property seek's answer can be a superset the
/// residual must narrow, so it has no exact-stream shortcut.
pub(super) fn compiled_conjuncts<'a>(
    node: Option<&NodePattern>,
    conjuncts: &'a [Expr],
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Cow<'a, [Expr]> {
    let Some(node) = node else {
        return Cow::Borrowed(conjuncts);
    };
    let Some(var) = node.variable.as_ref() else {
        return Cow::Borrowed(conjuncts);
    };
    let seeks: Vec<Option<Seek>> = conjuncts
        .iter()
        .map(|conjunct| leaf_seek(var, conjunct, graph, row, params))
        .collect();
    let id_range_serves = node.labels_serve_by_name() && seeks.iter().all(Option::is_none);
    let mut kept: Vec<Expr> = Vec::with_capacity(conjuncts.len());
    for (conjunct, seek) in conjuncts.iter().zip(&seeks) {
        let dropped = match seek {
            Some(Seek::Ids(_)) => true,
            Some(_) => false,
            None => {
                id_range_serves
                    && extract_id_bounds(
                        var,
                        std::slice::from_ref(conjunct),
                        None,
                        graph,
                        row,
                        params,
                    )
                    .is_some()
            }
        };
        if !dropped {
            kept.push(conjunct.clone());
        }
    }
    Cow::Owned(kept)
}
