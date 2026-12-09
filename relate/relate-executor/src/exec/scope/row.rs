//! Row-level scope operations: user-visible key walks, star-row filtering,
//! nested-body seed stripping, scope-binding carry, and post-write row
//! refresh.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use relate_core::Value;

use crate::overlay::ExecGraph;
use crate::row::Row;

/// The row's user-visible keys: every key the executor did not synthesize.
pub(crate) fn visible_keys(graph: &ExecGraph<'_>, row: &Row) -> Vec<String> {
    visible_keys_where(graph, row, |_| true)
}

/// The row's user-visible keys minus the star-excluded VALUE bindings —
/// the one visible-key walk over the exclusion, with an empty exclusion
/// set expressing "nothing excluded" as plainly as an absent one.
pub(crate) fn visible_keys_excluding(
    graph: &ExecGraph<'_>,
    row: &Row,
    excluded: &HashSet<String>,
) -> Vec<String> {
    visible_keys_where(graph, row, |k| !excluded.contains(k))
}

/// The one visible-key walk, parameterized by the per-key keep policy:
/// every reader — the plain walk ([`visible_keys`]), the star exclusion
/// ([`visible_keys_excluding`]) and the star DISTINCT pass's kept-column
/// list ([`star_distinct_columns`]) — is this walk plus its own
/// predicate, never a re-spelled keys/internality/collect chain.
fn visible_keys_where(
    graph: &ExecGraph<'_>,
    row: &Row,
    mut keep: impl FnMut(&str) -> bool,
) -> Vec<String> {
    row.keys()
        .filter(|k| !graph.is_internal_key(k) && keep(k))
        .cloned()
        .collect()
}

/// The one star-row keep relation: whether one incoming binding survives
/// a `*` projection — not star-excluded, or named by `kept` (the
/// explicit items' output names; at the row-assembly site, the
/// subclause-named bindings the parked sort keys and trailing filter
/// still read). The star DISTINCT key set, the star output row and the
/// finish tail's star retain are its readers.
pub(crate) fn star_keeps_binding(
    name: &str,
    excluded: &HashSet<String>,
    kept: &HashSet<String>,
) -> bool {
    !excluded.contains(name) || kept.contains(name)
}

/// The star DISTINCT pass's key columns: the row's user-visible kept
/// bindings, then the explicit items' output names not already among
/// them — [`star_keeps_binding`] as the ordered column list the
/// first-seen pass keys on.
pub(crate) fn star_distinct_columns(
    graph: &ExecGraph<'_>,
    row: &Row,
    excluded: &HashSet<String>,
    out_names: &[String],
) -> Vec<String> {
    let kept: HashSet<String> = out_names.iter().cloned().collect();
    let mut columns = visible_keys_where(graph, row, |k| star_keeps_binding(k, excluded, &kept));
    for name in out_names {
        relate_ir::push_unique(&mut columns, name.clone());
    }
    columns
}

/// The seed row of a nested body that sees the enclosing row as its whole
/// scope — the implicit-import forms `CALL { … }`, `CALL (*) { … }` and the
/// expression subqueries `EXISTS { … }` / `COUNT { … }` / `COLLECT { … }`:
/// the enclosing row without the clause engine's internal columns. A
/// `__`-prefixed slot (the match sink's parked `__ord*` sort keys, the
/// `__agg_*` seeds, other clause temporaries) describes the *enclosing*
/// clause and never the body's own state; a body that inherited one reads
/// it as its own and skips items it never evaluated.
///
/// Not for the imperative bodies (`exec_conditional`'s `WHEN`/`ELSE`
/// branches, `exec_foreach`'s per-element body): they run on the caller's
/// row unchanged — a sink projection only ever feeds the clause
/// immediately after its MATCH, so a `Conditional`/`Foreach` body can never
/// receive sink-parked `__ord*`/`__agg_*` rows, and no strip is needed.
pub(crate) fn nested_seed_row(graph: &ExecGraph<'_>, row: &Row) -> Row {
    let mut seed = row.clone();
    seed.retain(|name, _| !graph.is_internal_key(name));
    seed
}

/// Insert-if-absent so an existing binding wins — the one precedence
/// spelling: the row side ([`carry_scope_bindings`], over many rows) and
/// the scope side (`ExecScope::adopt_imports`, into the scope's own
/// bindings) are the same policy, never twins re-stated per site.
pub(super) fn carry_into_row(row: &mut Row, scope: &Row) {
    // The empty target takes the scope row whole: one clone (the schema is
    // shared), not a name-by-name rebuild.
    if row.is_empty() {
        row.clone_from(scope);
        return;
    }
    for (name, value) in scope {
        // A present binding wins without cloning its name.
        if !row.contains_key(name) {
            row.insert(name.clone(), value.clone());
        }
    }
}

/// Re-attach the importing-subquery scope bindings a `WITH` projection
/// dropped: a binding already present in the row is the body's own value
/// and wins — [`carry_into_row`] over each row. The keep-visible half of
/// the importing-subquery scope policy (the seed half is
/// [`nested_seed_row`]), shared by the `WITH` arm and the `CALL { … }`
/// NEXT-stage recursion — `ExecScope::adopt_imports` is the scope-side
/// twin of the same precedence.
pub(crate) fn carry_scope_bindings(rows: &mut [Row], scope: &Row) {
    for row in rows {
        carry_into_row(row, scope);
    }
}

/// Fold a write clause's effects back into the rows that drove it: a bound
/// entity the write updated is re-read from the store, and one the write
/// deleted becomes an **empty tombstone** — the same id, no labels, no
/// properties (a returned deleted node renders `()`).
/// The tombstone keeps the identity a later pattern needs: the clause
/// engine still matches a deleted-but-bound variable through it
/// (`node_ok`'s snapshot path), while a fresh scan of the store finds
/// nothing. A deleted entity is never refetched.
pub(crate) fn refresh_rows(graph: &ExecGraph<'_>, rows: &mut [Row]) {
    for row in rows {
        let keys: Vec<_> = row.keys().cloned().collect();
        for k in keys {
            match row.get(&k) {
                Some(Value::Node(n)) => {
                    if let Some(fresh) = graph.node(n.id) {
                        row.insert(k, Value::from_node(fresh));
                    } else if graph.is_deleted_node(n.id) {
                        row.insert(
                            k,
                            Value::from_node(relate_core::Node {
                                id: n.id,
                                labels: Arc::new(Vec::new()),
                                properties: relate_core::PropertyMap::share(BTreeMap::new()),
                            }),
                        );
                    }
                }
                Some(Value::Relationship(r)) => {
                    if let Some(fresh) = graph.rel(r.id) {
                        row.insert(k, Value::from_relationship(fresh));
                    } else if graph.is_deleted_rel(r.id) {
                        // Same tombstone contract as the node arm above: the
                        // identity survives (id, endpoints, type — what a
                        // later pattern matches on), the properties do not.
                        // A property read on the tombstone — `r.since` or
                        // the `r {.*}` projection — raises the one
                        // DeletedEntityAccess rejection, never the pre-delete
                        // map and never a silent `{}`.
                        row.insert(
                            k,
                            Value::from_relationship(relate_core::Relationship {
                                id: r.id,
                                start: r.start,
                                end: r.end,
                                rel_type: r.rel_type.clone(),
                                properties: relate_core::PropertyMap::share(BTreeMap::new()),
                            }),
                        );
                    }
                }
                _ => {}
            }
        }
    }
}
