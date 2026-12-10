//! Operator-ladder vocabulary shared by `match_clause`, `agg_fold`, `match_arm`,
//! `profile_chain`, `profile_tick`, and `dispatch`.

use relate_ir::{Expr, MatchMode, PathPattern};

use crate::frontier_decline::FrontierDeclineReason;
use crate::metrics::KernelRung;

/// The clause inputs the operator ladder and batch chain read, bundled so
/// signatures carry one value for the `MATCH` clause itself beside the
/// statement context (cap, projection, suffix, fold).
#[derive(Clone, Copy)]
pub(crate) struct MatchClauseInputs<'a> {
    pub(crate) optional: bool,
    pub(crate) match_mode: MatchMode,
    pub(crate) patterns: &'a [PathPattern],
    pub(crate) where_clause: Option<&'a Expr>,
}

/// Which operator took one `MATCH` clause down the ladder — the one
/// operator-state vocabulary (LABS-1117). The two facts the dispatcher
/// records project from this single value: [`MatchOperator::BatchChain`]
/// is the ADR-0468 `batched` fact, and [`MatchOperator::Rung`] carries
/// the clause's `KernelRung` (the walker included). The ladder returns
/// it, so a nested evaluation cannot contribute or overwrite one.
#[derive(Clone, Copy)]
pub(crate) enum MatchOperator {
    /// ADR-0468 (LABS-359): the batch scan/filter chain over `Chunk`.
    BatchChain,
    /// The traversal rung that served the clause: a contracted kernel
    /// (ADR-0473), the frontier rung (ADR-0478), the shortest-path route
    /// (ADR-0814), or the per-row walker (every decline's home).
    Rung(KernelRung),
}

impl MatchOperator {
    /// Whether the operator hands the dispatch layer a finished,
    /// **uncharged** container (ADR-0463, LABS-1077): the batch chain and
    /// the contracted chain/hub-star kernels build the whole container
    /// before returning, so the dispatcher charges its rows at the
    /// landing — while the walker (`match_clause.rs`) and the frontier
    /// rung (`frontier_run.rs`) charge every row at their own emission
    /// points and arrive charged. The one spelling of the
    /// charge-ownership fact, spelled exhaustively — a later rung fails
    /// compilation here until its charge owner is decided, never
    /// inheriting a silent default.
    pub(crate) fn hands_dispatch_a_finished_container(&self) -> bool {
        match self {
            MatchOperator::BatchChain | MatchOperator::Rung(KernelRung::Chain { .. }) => true,
            // The self-charging rungs: their emission points charge
            // every row before it lands, so their containers arrive
            // already charged.
            MatchOperator::Rung(KernelRung::FrontierNfa)
            | MatchOperator::Rung(KernelRung::ShortestRoute)
            | MatchOperator::Rung(KernelRung::Walker) => false,
        }
    }
}

/// The ladder's two non-row facts, one value the dispatcher carries to the
/// PROFILE tick: the operator that served the clause, and why the frontier
/// family did not (LABS-1437: the plan-time gate or the run-time decline).
/// Like the operator, the decline travels in the return value, so a nested
/// evaluation's ladder run cannot contribute or overwrite the enclosing
/// clause's.
#[derive(Clone, Copy)]
pub(crate) struct LadderFacts {
    pub(crate) operator: MatchOperator,
    pub(crate) frontier_decline: Option<FrontierDeclineReason>,
}

impl LadderFacts {
    /// A clause the per-row walker runs without the ladder (a `SEARCH`
    /// `MATCH`): the walker's rung, no frontier decline.
    pub(crate) fn walker() -> Self {
        LadderFacts {
            operator: MatchOperator::Rung(KernelRung::Walker),
            frontier_decline: None,
        }
    }
}
