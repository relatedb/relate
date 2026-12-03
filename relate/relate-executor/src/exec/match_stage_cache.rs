//! Per-stage hoisted state shared across streaming batches of a read-only
//! `MATCH` stage (`MatchStageCache`) and schema-keyed `match_scope` caching
//! (`ScopeCache`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::rc::Rc;

use relate_ir::{Expr, MatchMode, PathPattern};

use crate::frontier_decline::FrontierDeclineReason;
use crate::overlay::ExecGraph;
use crate::recency::RecencySlots;
use crate::row::{Row, SchemaKey};

use super::one_path::ResolvedPatterns;
use super::pushdown::{flatten_and_owned, match_scope};

const SCOPE_CACHE_CAP: NonZeroUsize = NonZeroUsize::new(4).expect("4 is non-zero");

struct ScopeEntry {
    schema: SchemaKey,
    scope: Rc<HashSet<String>>,
}

/// Per-schema cache of `match_scope(graph, row, patterns)` so entering rows
/// sharing an interned `Arc<RowSchema>` borrow the cached scope instead of
/// allocating a fresh `HashSet<String>` per row.
pub(crate) struct ScopeCache(RefCell<RecencySlots<ScopeEntry>>);

impl Default for ScopeCache {
    fn default() -> Self {
        Self(RefCell::new(RecencySlots::new(SCOPE_CACHE_CAP)))
    }
}

impl ScopeCache {
    pub(crate) fn get_or_insert(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        patterns: &[PathPattern],
    ) -> Rc<HashSet<String>> {
        let mut slots = self.0.borrow_mut();
        if let Some(hit) = slots.hit(|e| e.schema.is(row)) {
            return Rc::clone(&hit.scope);
        }
        let scope = Rc::new(match_scope(graph, row, patterns));
        slots.insert(ScopeEntry {
            schema: row.schema_key(),
            scope: Rc::clone(&scope),
        });
        scope
    }
}

/// Per-stage hoisted state shared across all streaming batches of one
/// read-only `Transform::Match` stage (never across write clauses or
/// statements): flattened `WHERE` conjuncts, resolved patterns (carrying
/// `WalkPlans` and `RouteCaches`), schema-keyed scopes, and sticky structural
/// decline flags for operators that cannot apply to the clause's shape.
pub(crate) struct MatchStageCache<'a> {
    pub(crate) conjuncts: Vec<Expr>,
    pub(crate) resolved: ResolvedPatterns<'a>,
    pub(crate) scopes: ScopeCache,
    pub(crate) frontier_declined: Cell<bool>,
    pub(crate) frontier_reason: Cell<Option<FrontierDeclineReason>>,
    pub(crate) ms_bfs_declined: Cell<bool>,
    pub(crate) batch_exists_declined: Cell<bool>,
}

impl<'a> MatchStageCache<'a> {
    pub(crate) fn new(
        graph: &ExecGraph<'_>,
        patterns: &'a [PathPattern],
        match_mode: MatchMode,
        where_clause: Option<&Expr>,
    ) -> Self {
        Self {
            conjuncts: where_clause.map(flatten_and_owned).unwrap_or_default(),
            resolved: ResolvedPatterns::resolve(graph, patterns, match_mode),
            scopes: ScopeCache::default(),
            frontier_declined: Cell::new(false),
            frontier_reason: Cell::new(None),
            ms_bfs_declined: Cell::new(false),
            batch_exists_declined: Cell::new(false),
        }
    }
}
