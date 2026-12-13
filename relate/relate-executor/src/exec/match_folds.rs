//! The MATCH-plus-aggregate fold family: the rungs in [`ANY_MODE_RUNGS`]
//! and [`DEFAULT_SINGLE_HOP_RUNGS`], in order, answering whether a fold
//! answers a plain `MATCH` together with the clauses after it. The
//! dispatcher asks over the real entering rows before it opens the
//! streaming chain; the chain gate (`match_chain`) asks the zero-rows
//! form ([`fold_would_take`]) before a mid-pipeline `MATCH` becomes a
//! streaming stage.

use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_ir::{Clause, Expr, MatchMode, PathPattern};

use crate::metrics::KernelRung;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::agg_fold::FoldedReturn;
use super::exists_probe::try_fold_boolean_count;
use super::frontier::frontier_count::try_fold_walk_count;

/// One fold rung over the shared context — the signature every rung
/// carries, so the ladder's tables name the rungs themselves, never an
/// adapter.
type Rung = fn(&FoldCtx<'_>) -> Result<Option<FoldedReturn>>;

/// The rungs that answer every match mode, in order: the boolean-count
/// probe, the walk-count kernel (a bounded REPEATABLE ELEMENTS quantified
/// pattern under a plain `count`), the zero-row MS-BFS popcount /
/// streaming `DISTINCT` fold, and the trail-free shortest-path count/length
/// fold.
const ANY_MODE_RUNGS: [(Rung, Option<KernelRung>); 4] = [
    (try_fold_boolean_count, None),
    (try_fold_walk_count, None),
    (
        super::frontier::ms_bfs::try_fold_ms_bfs_distinct,
        Some(KernelRung::FrontierNfa),
    ),
    (super::gpm::try_fold_shortest_return, None),
];

/// Which `MATCH` modes a fold rung admits.
///
/// `skip_rel` keeps one relationship out of the next hop (the `DIFFERENT
/// RELATIONSHIPS` rule). A single hop has nothing to skip so `DefaultOrSingleHop`
/// rungs still run on 1-hop `REPEATABLE ELEMENTS`, while `AnyMode` rungs handle
/// wider `REPEATABLE ELEMENTS` patterns directly (e.g. acyclic-chain count DP).
#[derive(Clone, Copy)]
enum RungModes {
    DefaultOrSingleHop,
    AnyMode,
}

impl RungModes {
    fn admits(self, match_mode: MatchMode, single_hop: bool) -> bool {
        match self {
            Self::AnyMode => true,
            Self::DefaultOrSingleHop => {
                single_hop || !matches!(match_mode, MatchMode::RepeatableElements)
            }
        }
    }
}

/// The single-hop and count-fold rungs, in order: the composable morsel
/// aggregate fold (grouped and ungrouped aggregates via morsel execution),
/// followed by the unified chain count fold (`degree_count` + `chain_dp` +
/// `BothEndDegreePlan` / `HeadHopDegreePlan` + parallel morsel count).
const DEFAULT_SINGLE_HOP_RUNGS: [(Rung, RungModes); 2] = [
    (
        super::morsel_agg::try_fold_morsel_agg,
        RungModes::DefaultOrSingleHop,
    ),
    (
        super::morsel_pipeline::try_fold_morsel_count,
        RungModes::AnyMode,
    ),
];

/// Everything every rung reads, split once: the clause at the head with
/// its patterns and `WHERE`, and the clauses after it. The head is a
/// plain `MATCH` — not `OPTIONAL`, no `SEARCH` — the facts the ladder's
/// entry checks and the rungs rely on.
pub(crate) struct FoldCtx<'a> {
    pub(super) graph: &'a ExecGraph<'a>,
    pub(super) rows: &'a [Row],
    pub(super) clauses: &'a [Clause],
    pub(super) params: &'a BTreeMap<String, Value>,
    pub(super) patterns: &'a [PathPattern],
    pub(super) where_clause: Option<&'a Expr>,
    pub(super) match_mode: MatchMode,
    pub(super) tail: &'a [Clause],
    /// The clause's VALUE scope — the one scope fact every rung's compile
    /// reads ([`crate::ctx::ExecCtx::value_scope`]'s derivation, threaded
    /// through the ladder so no rung fabricates an empty one while the
    /// clause runs under real VALUE constants).
    pub(super) value_scope: crate::eval::ValueScope<'a>,
}

/// Whether any fold would take the `MATCH` at `clauses[0]` — the streaming
/// chain's question (`match_chain`), asked before a mid-pipeline `MATCH`
/// becomes a streaming stage. It runs the same ladder over **no** rows and
/// discards the answer, so it sees exactly the rungs that are total over
/// an empty row set — the aggregate folds, which recognize the shape and
/// yield their empty answer. A rung that gates on the entering rows (the
/// chain count asks for exactly one) is invisible to the probe: such a
/// clause streams, and the streaming chain answers what the fold would
/// have — a routing choice, never a different answer.
pub(crate) fn fold_would_take(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    value_scope: crate::eval::ValueScope<'_>,
) -> Result<bool> {
    Ok(try_match_folds(graph, &[], clauses, params, value_scope)?.is_some())
}

/// The fold family's answer for the `MATCH` at `clauses[0]` together with
/// the clauses after it, over the entering `rows`, if a fold takes it.
pub(crate) fn try_match_folds(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    value_scope: crate::eval::ValueScope<'_>,
) -> Result<Option<(FoldedReturn, Option<KernelRung>)>> {
    let Some((
        Clause::Match {
            optional: false,
            patterns,
            where_clause,
            match_mode,
            search: None,
            ..
        },
        tail,
    )) = clauses.split_first()
    else {
        return Ok(None);
    };
    let ctx = FoldCtx {
        graph,
        rows,
        clauses,
        params,
        patterns,
        where_clause: where_clause.as_ref(),
        match_mode: *match_mode,
        tail,
        value_scope,
    };
    for (rung, kernel) in ANY_MODE_RUNGS {
        if let Some(folded) = rung(&ctx)? {
            return Ok(Some((folded, kernel)));
        }
    }
    let single_hop = patterns.len() == 1
        && patterns[0].rels.len() == 1
        && !patterns[0].rels[0].var_length
        && !patterns[0]
            .elements
            .iter()
            .any(|e| matches!(e, relate_ir::PatternElement::Quantified(_)));
    for (rung, modes) in DEFAULT_SINGLE_HOP_RUNGS {
        if modes.admits(*match_mode, single_hop) {
            if let Some(folded) = rung(&ctx)? {
                return Ok(Some((folded, None)));
            }
        }
    }
    Ok(None)
}
