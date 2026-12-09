//! Projection and scope-name helpers: `RETURN`/`WITH` item naming,
//! `*`-expansion column sets, pattern bound-name walking, and rectangular
//! result-column reads.

use std::collections::HashSet;

use relate_core::{Result, Value};
use relate_ir::{
    walk_pattern_elements, CallScope, Clause, Expr, PathPattern, PatternElement, Projection,
    SingleQuery,
};
use relate_names::SmallName;

use crate::overlay::is_internal_column;
use crate::row::Row;

/// The output names of a projection's non-`*` items, in item order —
/// the one walk the parked-prefix check, the sink's output names and the
/// result-column models read.
pub(crate) fn projection_names(items: &[Projection]) -> Vec<String> {
    items
        .iter()
        .enumerate()
        .filter(|(_, p)| !is_star_item(p))
        .map(|(i, p)| p.output_name(i))
        .collect()
}

/// A result column of a rectangular projection row: every projection path
/// binds each result column name — and, at projection time, every parked
/// `__ord*` sort key (`park_order_keys`) — on every row by contract, so a
/// missing name is a bug, not a null. The sites that assert it: the result
/// materialization (`return_result`), the named-column reads
/// ([`fill_columns`] — the parked-key readback and the DISTINCT key
/// extraction both go through it), the sink's output construction, and the
/// declared-column move (`take_declared_columns`).
pub(crate) fn result_column<'r>(row: &'r Row, name: &str) -> &'r Value {
    row.get(name)
        .expect("projection rows carry every result column")
}

/// Whether the projection produces `name` as one of its output columns.
pub(crate) fn projects_name(items: &[Projection], name: &SmallName) -> bool {
    // The projected output names are the String rendering domain; the
    // IR variable probes them through the text bridge.
    name.with_str(|text| projects_name_text(items, text))
}

fn projects_name_text(items: &[Projection], name: &str) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(index, item)| !is_star_item(item) && item.output_name(index) == name)
}

/// The one walk of the names a path pattern BINDS: its path names (the outer
/// path variable and a named parenthesized subpath), every declared node and
/// relationship variable, then the element variables sunk in document order
/// through the canonical [`for_each_gpm_element_name`] walk (recursing into
/// quantified sub-paths). The names an element *reads* (its predicate,
/// property map, label expression) are not bindings — they reach the trim
/// through the IR's `clause_read_vars`, not this sink.
///
/// Order-preserving dedup applies uniformly across all phases (the caller's
/// sink is order-sensitive — `RETURN *` / `WITH *` column order and subquery
/// export columns — so each bound name is yielded once in first-seen order).
/// Every sink — null-binding, scope-set insertion, ordered column push —
/// differs only in what it does with the name.
pub(crate) fn for_each_pattern_bound_name(pattern: &PathPattern, sink: &mut impl FnMut(&str)) {
    let mut seen = HashSet::new();
    let mut emit = |text: &str| {
        if seen.insert(text.to_string()) {
            sink(text);
        }
    };
    // The names ride the IR's own representation; each sink call renders
    // through the allocation-free text read.
    for name in pattern.path_names() {
        name.with_str(&mut emit);
    }
    if let Some(name) = pattern.length_variable.as_deref() {
        name.with_str(&mut emit);
    }
    for node in &pattern.nodes {
        if let Some(variable) = &node.variable {
            variable.with_str(&mut emit);
        }
    }
    for rel in &pattern.rels {
        if let Some(variable) = &rel.variable {
            variable.with_str(&mut emit);
        }
    }
    for_each_gpm_element_name(&pattern.elements, &mut emit);
}

/// The one walk of the names a pattern element BINDS: each element's own
/// variable, recursing into quantified sub-paths, through the canonical
/// element walk.
fn for_each_gpm_element_name(elements: &[PatternElement], sink: &mut impl FnMut(&str)) {
    walk_pattern_elements(elements, &mut |payload| {
        if let Some(name) = payload.variable() {
            name.with_str(|text| sink(text));
        }
    });
}

/// Append `name` to `dst` if it is not already present, preserving first-seen
/// order. Shared by star-column, pre-call scope, and naked-import collectors so
/// order-preserving name dedup has one spelling.
pub(crate) fn push_unique(dst: &mut Vec<String>, name: String) {
    if !dst.contains(&name) {
        dst.push(name);
    }
}

/// The names a `RETURN *`/`WITH *` expands when there is no row to read them
/// off — delegated to [`relate_planner::scope_names_before_return`] so empty
/// tables and void `OPTIONAL CALL` padding see the exact scope validation
/// sees (including `NEXT` seeds, `CALL { … }` exports, `REPORT STATUS AS`,
/// and `SHOW … YIELD` columns), filtered by `star_excluded` and sorted like
/// the non-empty row path.
pub(crate) fn star_scope_names_seeded(
    clauses: &[Clause],
    seed: &[String],
    star_excluded: &HashSet<String>,
) -> Result<Vec<String>> {
    let mut names = relate_planner::scope_names_before_return(clauses, seed.to_vec())?;
    if !star_excluded.is_empty() {
        names.retain(|name| !star_excluded.contains(name));
    }
    names.sort();
    Ok(names)
}

/// The scope standing immediately before a `CALL` clause: the names declared
/// by the preceding `clauses` plus any `NEXT` seed columns and enclosing scope
/// bindings from `part_scope`. Shared by void `OPTIONAL CALL` padding and
/// concluding `CALL` column resolution so both read the pre-call scope through
/// one walk.
pub(crate) fn scope_names_before_call(
    graph: &crate::overlay::ExecGraph<'_>,
    clauses: &[Clause],
    part_scope: Option<&super::ExecScope>,
) -> Result<Vec<String>> {
    let seed_columns = part_scope.map_or(&[][..], super::ExecScope::seed_columns);
    let mut names = star_scope_names_seeded(clauses, seed_columns, super::empty_name_set())?;
    if let Some(scope) = part_scope {
        for key in super::visible_keys(graph, scope.bindings()) {
            push_unique(&mut names, key);
        }
    }
    Ok(names)
}

/// Whether one projection item is the `*` item — the one spelling of the
/// per-item predicate every use site derives from.
pub(crate) fn is_star_item(item: &Projection) -> bool {
    matches!(item.expr, Expr::Star)
}

/// Whether a projection's item list carries a `*` item — the one spelling
/// of the list-level predicate, consulted by [`return_columns`] (which
/// expands it) and the liveness walk (`pushdown`, which gives up on it).
pub(crate) fn has_star_item(items: &[Projection]) -> bool {
    items.iter().any(is_star_item)
}

/// The terminal `RETURN` of one UNION arm: its clause list (the declared
/// scope a `*` item expands) and its projection items. `None` when the arm
/// does not conclude in a `RETURN` (a `WHEN` body, `FINISH`, a write). The
/// one probe of that fact — [`return_columns`]'s callers read it instead of
/// each re-opening `clauses.last()`.
pub(crate) fn terminal_return_items(part: &SingleQuery) -> Option<(&[Clause], &[Projection])> {
    match part.clauses.last()? {
        Clause::Return { items, .. } => Some((part.clauses.as_slice(), items.as_slice())),
        _ => None,
    }
}

/// The `__` namespace reservation (OPLANE_REQ-00328162): no user-authored
/// output name (alias) may fall in the internal `__` namespace on an
/// optimized path. The match sink and the aggregate folds are those paths —
/// each declines a colliding alias so the ordinary projection, which treats
/// every name as a user column, answers it. Parked `ORDER BY` keys are not a
/// reason to decline: their prefix is chosen to miss every result column
/// (`order::OrderKeys`).
pub(crate) fn projection_collides_with_internal_names(items: &[Projection]) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(index, item)| is_internal_column(&item.output_name(index)))
}

/// Whether two items resolve to the same output column name.
///
/// The front-end's `ColumnNameConflict` check compares parser-level names
/// (verbatim source text), while [`Projection::output_name`] canonicalizes —
/// so `n.name` and `` n.`name` `` pass that check yet resolve alike. A path
/// that writes items over one row by name would collapse them; the match sink
/// declines such a projection and leaves it to the ordinary projection.
pub(crate) fn projection_repeats_output_name(items: &[Projection]) -> bool {
    let mut seen = HashSet::new();
    items
        .iter()
        .enumerate()
        .any(|(index, item)| !seen.insert(item.output_name(index)))
}

/// The result columns of a `RETURN`/`WITH` item list: the names its `*`
/// item expands, followed by every non-star item's output name. `star` is
/// called only when the list has a `*` item, so each caller picks the
/// expansion source (the first row's visible keys, the declared scope for
/// an empty table, the `WITH`'s carried-over scope). Dedup-preserving: the
/// first occurrence wins, so an explicit item repeating a star name keeps
/// the star's place.
pub(crate) fn return_columns(
    items: &[Projection],
    star: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    let mut columns = if has_star_item(items) {
        star()?
    } else {
        Vec::new()
    };
    for (index, item) in items.iter().enumerate() {
        if is_star_item(item) {
            continue;
        }
        push_unique(&mut columns, item.output_name(index));
    }
    Ok(columns)
}

/// The names a `CALL { … }` clause reads from the enclosing row, or `None`
/// when its scope reads the whole row (the naked `CALL { … }` and
/// `CALL (*) { … }` forms). The one statement of that rule, at the
/// granularity both liveness walks need: the `UNWIND` source strip asks
/// whether a given column is among them (`unwind`), the expression
/// liveness pass takes the whole set (`pushdown::live_from`).
pub(crate) fn call_scope_reads(scope: &CallScope) -> Option<&[SmallName]> {
    match scope {
        CallScope::Vars(vars) => Some(vars),
        CallScope::None | CallScope::Wildcard => None,
    }
}

/// Refill `out` with the row's named columns, cloned — the one spelling of
/// the named-column read, beside the [`result_column`] invariant it
/// asserts. A caller that owns a buffer across rows refills it; one that
/// needs a fresh vector wraps this.
pub(crate) fn fill_columns<'n>(
    row: &Row,
    names: impl IntoIterator<Item = &'n str>,
    out: &mut Vec<Value>,
) {
    out.clear();
    out.extend(
        names
            .into_iter()
            .map(|name| result_column(row, name).clone()),
    );
}
